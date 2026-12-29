//! Zero-copy Vulkan GPU converter: imports PipeWire DMA-BUF FDs (`VK_EXT_external_memory_dma_buf` +
//! `VK_EXT_image_drm_format_modifier`), runs `convert.comp` (BGRA/RGBA -> BT.709 NV12 + 4-tap area downscale),
//! and writes into a device-local NV12 `VkBuffer` exported via `VK_KHR_external_memory_fd` (`OPAQUE_FD`)
//! for zero-copy CUDA/NVENC consumption.

use ash::vk;
use std::ffi::{CStr, CString};
use std::os::unix::io::RawFd;

const CONVERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/convert.spv"));

#[repr(C)]
#[derive(Clone, Copy)]
struct PushParams {
    dst_w: u32,
    dst_h: u32,
    y_stride: u32,
    uv_offset: u32,
    taps_x: f32,
    taps_y: f32,
    swap_rb: u32,
    _pad: u32,
}

pub struct VkConverter {
    _entry: ash::Entry,
    instance: ash::Instance,
    phys: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    qf_index: u32,
    ext_mem_fd: ash::khr::external_memory_fd::Device,

    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,

    sampler: vk::Sampler,
    ds_layout: vk::DescriptorSetLayout,
    ds_pool: vk::DescriptorPool,
    ds: vk::DescriptorSet,
    pipe_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,

    out_buf: vk::Buffer,
    out_mem: vk::DeviceMemory,
    pub out_fd: RawFd,
    pub out_size: u64,
    pub dst_w: u32,
    pub dst_h: u32,
    pub y_stride: u32,
    pub uv_offset: u32,

    pub supported_modifiers: Vec<u64>,
    pub gpu_name: String,
}

impl VkConverter {
    pub fn new(dst_w: u32, dst_h: u32) -> Result<Self, String> {
        unsafe {
            let entry = ash::Entry::load().map_err(|e| format!("libvulkan load failed: {e}"))?;
            let app_name = CString::new("Quantize").unwrap();
            let app_info = vk::ApplicationInfo::default()
                .application_name(&app_name)
                .api_version(vk::make_api_version(0, 1, 2, 0));
            let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
            let instance = entry.create_instance(&create_info, None).map_err(|e| format!("vkCreateInstance: {e}"))?;

            let devices = instance.enumerate_physical_devices().map_err(|e| format!("vkEnumeratePhysicalDevices: {e}"))?;
            let required_exts: [&CStr; 4] = [
                ash::khr::external_memory_fd::NAME,
                ash::ext::external_memory_dma_buf::NAME,
                ash::ext::image_drm_format_modifier::NAME,
                ash::khr::bind_memory2::NAME,
            ];

            let mut chosen = None;
            for p in devices {
                let props = instance.get_physical_device_properties(p);
                let exts = instance.enumerate_device_extension_properties(p).unwrap_or_default();
                let has_all = required_exts.iter().all(|req| {
                    exts.iter().any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == *req)
                });
                if !has_all {
                    continue;
                }
                let qfs = instance.get_physical_device_queue_family_properties(p);
                let Some(qf) = qfs.iter().position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE)) else {
                    continue;
                };
                let is_discrete = props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
                if chosen.is_none() || is_discrete {
                    let name = CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy().into_owned();
                    chosen = Some((p, qf as u32, name));
                    if is_discrete {
                        break;
                    }
                }
            }

            let Some((phys, qf_index, gpu_name)) = chosen else {
                instance.destroy_instance(None);
                return Err("No Vulkan GPU with DMA-BUF + DRM modifier + external memory FD support".into());
            };

            // Query supported DRM modifiers for B8G8R8A8_UNORM sampled images
            let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fmt_props2 = vk::FormatProperties2::default().push_next(&mut mod_list);
            instance.get_physical_device_format_properties2(phys, vk::Format::B8G8R8A8_UNORM, &mut fmt_props2);
            let mut mod_props = vec![vk::DrmFormatModifierPropertiesEXT::default(); mod_list.drm_format_modifier_count as usize];
            let mut supported_modifiers = Vec::new();
            if !mod_props.is_empty() {
                let mut mod_list2 = vk::DrmFormatModifierPropertiesListEXT::default()
                    .drm_format_modifier_properties(&mut mod_props);
                let mut fmt_props2b = vk::FormatProperties2::default().push_next(&mut mod_list2);
                instance.get_physical_device_format_properties2(phys, vk::Format::B8G8R8A8_UNORM, &mut fmt_props2b);
                for mp in &mod_props {
                    if mp.drm_format_modifier_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
                        && mp.drm_format_modifier_plane_count == 1
                    {
                        supported_modifiers.push(mp.drm_format_modifier);
                    }
                }
            }
            // Prefer linear last so tiled GPU modifiers win when compositor supports them
            supported_modifiers.sort_by_key(|&m| if m == 0 { 1 } else { 0 });

            let prio = [1.0f32];
            let q_info = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf_index).queue_priorities(&prio)];
            let ext_ptrs: Vec<*const i8> = required_exts.iter().map(|c| c.as_ptr()).collect();
            let dev_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&q_info)
                .enabled_extension_names(&ext_ptrs);
            let device = instance.create_device(phys, &dev_info, None).map_err(|e| format!("vkCreateDevice: {e}"))?;
            let queue = device.get_device_queue(qf_index, 0);
            let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);

            // Command pool & buffer & fence
            let cmd_pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(qf_index),
                    None,
                )
                .map_err(|e| format!("vkCreateCommandPool: {e}"))?;
            let cmd_buf = device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(cmd_pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(|e| format!("vkAllocateCommandBuffers: {e}"))?[0];
            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| format!("vkCreateFence: {e}"))?;

            // Sampler
            let sampler = device
                .create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                    None,
                )
                .map_err(|e| format!("vkCreateSampler: {e}"))?;

            // Descriptor set layout (binding 0 = combined image sampler, binding 1 = storage buffer)
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let ds_layout = device
                .create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
                .map_err(|e| format!("vkCreateDescriptorSetLayout: {e}"))?;

            let pool_sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
            ];
            let ds_pool = device
                .create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&pool_sizes), None)
                .map_err(|e| format!("vkCreateDescriptorPool: {e}"))?;
            let ds = device
                .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(ds_pool).set_layouts(&[ds_layout]))
                .map_err(|e| format!("vkAllocateDescriptorSets: {e}"))?[0];

            // Pipeline
            let push_range = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(std::mem::size_of::<PushParams>() as u32)];
            let pipe_layout = device
                .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[ds_layout]).push_constant_ranges(&push_range), None)
                .map_err(|e| format!("vkCreatePipelineLayout: {e}"))?;

            let code: Vec<u32> = CONVERT_SPV
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let shader = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)
                .map_err(|e| format!("vkCreateShaderModule: {e}"))?;
            let entry_name = CString::new("main").unwrap();
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(shader)
                .name(&entry_name);
            let pipe_info = [vk::ComputePipelineCreateInfo::default().stage(stage).layout(pipe_layout)];
            let pipeline = device
                .create_compute_pipelines(vk::PipelineCache::null(), &pipe_info, None)
                .map_err(|(_, e)| format!("vkCreateComputePipelines: {e}"))?[0];
            device.destroy_shader_module(shader, None);

            // Output NV12 buffer (exported as OPAQUE_FD for zero-copy CUDA import)
            let y_stride = (dst_w + 3) & !3;
            let uv_offset = y_stride * dst_h;
            let out_size = (uv_offset + y_stride * (dst_h / 2)) as u64;

            let mut ext_buf_info = vk::ExternalMemoryBufferCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let buf_info = vk::BufferCreateInfo::default()
                .push_next(&mut ext_buf_info)
                .size(out_size)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let out_buf = device.create_buffer(&buf_info, None).map_err(|e| format!("vkCreateBuffer: {e}"))?;
            let reqs = device.get_buffer_memory_requirements(out_buf);
            let mem_type = Self::find_mem_type(&instance, phys, reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .ok_or("No DEVICE_LOCAL memory type for NV12 output buffer")?;

            let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(out_buf);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .push_next(&mut export_alloc)
                .push_next(&mut dedicated)
                .allocation_size(reqs.size)
                .memory_type_index(mem_type);
            let out_mem = device.allocate_memory(&alloc_info, None).map_err(|e| format!("vkAllocateMemory(out): {e}"))?;
            device.bind_buffer_memory(out_buf, out_mem, 0).map_err(|e| format!("vkBindBufferMemory: {e}"))?;

            let fd_info = vk::MemoryGetFdInfoKHR::default()
                .memory(out_mem)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let out_fd = ext_mem_fd.get_memory_fd(&fd_info).map_err(|e| format!("vkGetMemoryFdKHR: {e}"))?;

            // Bind output buffer to descriptor binding 1 once
            let buf_desc = [vk::DescriptorBufferInfo::default().buffer(out_buf).offset(0).range(out_size)];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&buf_desc)];
            device.update_descriptor_sets(&write, &[]);

            Ok(VkConverter {
                _entry: entry,
                instance,
                phys,
                device,
                queue,
                qf_index,
                ext_mem_fd,
                cmd_pool,
                cmd_buf,
                fence,
                sampler,
                ds_layout,
                ds_pool,
                ds,
                pipe_layout,
                pipeline,
                out_buf,
                out_mem,
                out_fd,
                out_size: reqs.size,
                dst_w,
                dst_h,
                y_stride,
                uv_offset,
                supported_modifiers,
                gpu_name,
            })
        }
    }

    /// Query DRM modifiers usable for DMA-BUF import on the default GPU (before creating a sized converter).
    pub fn query_modifiers() -> Vec<u64> {
        Self::new(64, 64).map(|v| v.supported_modifiers.clone()).unwrap_or_default()
    }

    unsafe fn find_mem_type(instance: &ash::Instance, phys: vk::PhysicalDevice, type_bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        let props = instance.get_physical_device_memory_properties(phys);
        for i in 0..props.memory_type_count {
            if (type_bits & (1 << i)) != 0 && props.memory_types[i as usize].property_flags.contains(flags) {
                return Some(i);
            }
        }
        None
    }

    /// Import a PipeWire DMA-BUF FD into Vulkan, run `convert.comp` (BGRA/RGBA -> NV12 + downscale),
    /// and synchronize so `self.out_fd` (shared with CUDA) holds the finished NV12 frame.
    pub fn convert_dmabuf(
        &self,
        fd: RawFd,
        src_w: u32,
        src_h: u32,
        modifier: u64,
        stride: u32,
        offset: u32,
        swap_rb: bool,
    ) -> Result<(), String> {
        unsafe {
            let dup_fd = libc::dup(fd);
            if dup_fd < 0 {
                return Err("dup(dmabuf_fd) failed".into());
            }

            let vk_fmt = if swap_rb { vk::Format::R8G8B8A8_UNORM } else { vk::Format::B8G8R8A8_UNORM };
            let use_mod = modifier != 0x00ff_ffff_ffff_ffffu64; // DRM_FORMAT_MOD_INVALID

            let plane_layout = [vk::SubresourceLayout {
                offset: offset as u64,
                size: 0,
                row_pitch: stride as u64,
                array_pitch: 0,
                depth_pitch: 0,
            }];
            let mut drm_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(modifier)
                .plane_layouts(&plane_layout);
            let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

            let mut img_info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk_fmt)
                .extent(vk::Extent3D { width: src_w, height: src_h, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(if use_mod { vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT } else { vk::ImageTiling::LINEAR })
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext_img);
            if use_mod {
                img_info = img_info.push_next(&mut drm_explicit);
            }

            let image = match self.device.create_image(&img_info, None) {
                Ok(i) => i,
                Err(e) => {
                    libc::close(dup_fd);
                    return Err(format!("vkCreateImage(dmabuf): {e}"));
                }
            };

            let reqs = self.device.get_image_memory_requirements(image);
            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            let fd_bits = if self
                .ext_mem_fd
                .get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, dup_fd, &mut fd_props)
                .is_ok()
            {
                reqs.memory_type_bits & fd_props.memory_type_bits
            } else {
                reqs.memory_type_bits
            };
            let mem_type = Self::find_mem_type(&self.instance, self.phys, fd_bits, vk::MemoryPropertyFlags::empty())
                .or_else(|| Self::find_mem_type(&self.instance, self.phys, reqs.memory_type_bits, vk::MemoryPropertyFlags::empty()));
            let Some(mem_type) = mem_type else {
                self.device.destroy_image(image, None);
                libc::close(dup_fd);
                return Err("No compatible Vulkan memory type for DMA-BUF".into());
            };

            let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(dup_fd);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc = vk::MemoryAllocateInfo::default()
                .push_next(&mut import_fd)
                .push_next(&mut dedicated)
                .allocation_size(reqs.size)
                .memory_type_index(mem_type);

            let mem = match self.device.allocate_memory(&alloc, None) {
                Ok(m) => m, // Vulkan now owns dup_fd
                Err(e) => {
                    self.device.destroy_image(image, None);
                    libc::close(dup_fd);
                    return Err(format!("vkAllocateMemory(dmabuf): {e}"));
                }
            };

            if let Err(e) = self.device.bind_image_memory(image, mem, 0) {
                self.device.destroy_image(image, None);
                self.device.free_memory(mem, None);
                return Err(format!("vkBindImageMemory: {e}"));
            }

            let view_info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk_fmt)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let view = match self.device.create_image_view(&view_info, None) {
                Ok(v) => v,
                Err(e) => {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(mem, None);
                    return Err(format!("vkCreateImageView: {e}"));
                }
            };

            // Bind imported image to descriptor binding 0
            let img_desc = [vk::DescriptorImageInfo::default()
                .sampler(self.sampler)
                .image_view(view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let write = [vk::WriteDescriptorSet::default()
                .dst_set(self.ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_desc)];
            self.device.update_descriptor_sets(&write, &[]);

            // Record compute pass
            let _ = self.device.reset_fences(&[self.fence]);
            let _ = self.device.reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty());
            self.device
                .begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|e| format!("vkBeginCommandBuffer: {e}"))?;

            let to_read = [vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .dst_queue_family_index(self.qf_index)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })];
            self.device.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_read,
            );

            self.device.cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            self.device.cmd_bind_descriptor_sets(self.cmd_buf, vk::PipelineBindPoint::COMPUTE, self.pipe_layout, 0, &[self.ds], &[]);

            let scaling = src_w != self.dst_w || src_h != self.dst_h;
            let params = PushParams {
                dst_w: self.dst_w,
                dst_h: self.dst_h,
                y_stride: self.y_stride,
                uv_offset: self.uv_offset,
                taps_x: if scaling { 0.25 / self.dst_w as f32 } else { 0.0 },
                taps_y: if scaling { 0.25 / self.dst_h as f32 } else { 0.0 },
                swap_rb: 0, // vk_fmt already maps B8G8R8A8 / R8G8B8A8 to shader .rgb!
                _pad: 0,
            };
            let p_bytes = std::slice::from_raw_parts(&params as *const PushParams as *const u8, std::mem::size_of::<PushParams>());
            self.device.cmd_push_constants(self.cmd_buf, self.pipe_layout, vk::ShaderStageFlags::COMPUTE, 0, p_bytes);

            let gx = ((self.dst_w + 3) / 4 + 15) / 16;
            let gy = ((self.dst_h + 1) / 2 + 15) / 16;
            self.device.cmd_dispatch(self.cmd_buf, gx, gy, 1);

            let out_barrier = [vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)
                .src_queue_family_index(self.qf_index)
                .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .buffer(self.out_buf)
                .offset(0)
                .size(vk::WHOLE_SIZE)];
            self.device.cmd_pipeline_barrier(
                self.cmd_buf,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &out_barrier,
                &[],
            );

            self.device.end_command_buffer(self.cmd_buf).map_err(|e| format!("vkEndCommandBuffer: {e}"))?;
            let bufs = [self.cmd_buf];
            let submit = [vk::SubmitInfo::default().command_buffers(&bufs)];
            self.device.queue_submit(self.queue, &submit, self.fence).map_err(|e| format!("vkQueueSubmit: {e}"))?;
            let wait_res = self.device.wait_for_fences(&[self.fence], true, 2_000_000_000);

            self.device.destroy_image_view(view, None);
            self.device.destroy_image(image, None);
            self.device.free_memory(mem, None);

            wait_res.map_err(|e| format!("vkWaitForFences: {e}"))
        }
    }
}

impl Drop for VkConverter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            if self.out_fd >= 0 {
                libc::close(self.out_fd);
            }
            self.device.destroy_buffer(self.out_buf, None);
            self.device.free_memory(self.out_mem, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.pipe_layout, None);
            self.device.destroy_descriptor_pool(self.ds_pool, None);
            self.device.destroy_descriptor_set_layout(self.ds_layout, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
