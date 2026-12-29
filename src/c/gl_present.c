/* Lightweight EGL + OpenGL ES 3.0 GPU Presenter for Quantize.
 * Renders native-resolution NV12 / YUV420P video frames directly via GPU BT.709/BT.601 shader
 * (zero CPU sws_scale, zero resolution cap, 240+ FPS) and composites the premultiplied RGBA
 * UI Canvas overlay on top in a single pass. Supports Wayland (`libwayland-egl`) and X11.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>

#ifndef EGL_PLATFORM_WAYLAND_KHR
#define EGL_PLATFORM_WAYLAND_KHR 0x31D8
#endif
#ifndef EGL_PLATFORM_X11_KHR
#define EGL_PLATFORM_X11_KHR 0x31D5
#endif

typedef void *(*PfnWlEglWinCreate)(void *surface, int w, int h);
typedef void  (*PfnWlEglWinResize)(void *egl_win, int w, int h, int dx, int dy);
typedef void  (*PfnWlEglWinDestroy)(void *egl_win);

typedef struct {
    EGLDisplay dpy;
    EGLConfig  cfg;
    EGLContext ctx;
    EGLSurface surf;
    void *wl_egl_lib;
    void *wl_egl_win;
    PfnWlEglWinResize  wl_resize;
    PfnWlEglWinDestroy wl_destroy;

    int win_w, win_h;

    GLuint vao;
    GLuint prog_vid;
    GLuint prog_ui;

    /* Video uniforms */
    GLint u_vid_rect;
    GLint u_vid_size;
    GLint u_vid_rad;
    GLint u_vid_fmt;
    GLint u_vid_full;
    GLint u_vid_bt709;

    /* Video textures */
    GLuint tex_y, tex_uv, tex_u, tex_v;
    uint32_t vid_w, vid_h;
    int vid_fmt;
    uint64_t vid_serial;
    int vid_full, vid_bt709;

    /* UI overlay texture */
    GLuint tex_ui;
    uint32_t ui_w, ui_h;
} OcGl;

static const char *VS_QUAD =
    "#version 300 es\n"
    "uniform vec4 u_rect;\n" /* x0, y0, x1, y1 in NDC */
    "out vec2 v_uv;\n"
    "void main() {\n"
    "    vec2 p = vec2((gl_VertexID & 1) != 0 ? 1.0 : 0.0, (gl_VertexID & 2) != 0 ? 1.0 : 0.0);\n"
    "    v_uv = p;\n"
    "    vec2 ndc = vec2(mix(u_rect.x, u_rect.z, p.x), mix(u_rect.w, u_rect.y, p.y));\n"
    "    gl_Position = vec4(ndc, 0.0, 1.0);\n"
    "}\n";

static const char *FS_VID =
    "#version 300 es\n"
    "precision highp float;\n"
    "in vec2 v_uv;\n"
    "out vec4 o_col;\n"
    "uniform sampler2D s_y;\n"
    "uniform sampler2D s_uv;\n"
    "uniform sampler2D s_u;\n"
    "uniform sampler2D s_v;\n"
    "uniform int u_fmt;\n"      /* 1 = NV12, 2 = YUV420P */
    "uniform int u_full;\n"     /* 1 = full range, 0 = limited */
    "uniform int u_bt709;\n"    /* 1 = BT.709, 0 = BT.601 */
    "uniform vec2 u_size;\n"    /* dst rect size in physical px */
    "uniform float u_rad;\n"    /* corner radius in physical px */
    "void main() {\n"
    "    float y = texture(s_y, v_uv).r;\n"
    "    float u, v;\n"
    "    if (u_fmt == 1) {\n"
    "        vec2 uv = texture(s_uv, v_uv).rg;\n"
    "        u = uv.x; v = uv.y;\n"
    "    } else {\n"
    "        u = texture(s_u, v_uv).r;\n"
    "        v = texture(s_v, v_uv).r;\n"
    "    }\n"
    "    if (u_full == 0) {\n"
    "        y = (y - 16.0 / 255.0) * (255.0 / 219.0);\n"
    "        u = (u - 128.0 / 255.0) * (255.0 / 224.0);\n"
    "        v = (v - 128.0 / 255.0) * (255.0 / 224.0);\n"
    "    } else {\n"
    "        u -= 0.5;\n"
    "        v -= 0.5;\n"
    "    }\n"
    "    vec3 rgb;\n"
    "    if (u_bt709 != 0) {\n"
    "        rgb = vec3(y + 1.5748 * v, y - 0.187324 * u - 0.468124 * v, y + 1.8556 * u);\n"
    "    } else {\n"
    "        rgb = vec3(y + 1.402 * v, y - 0.344136 * u - 0.714136 * v, y + 1.772 * u);\n"
    "    }\n"
    "    float a = 1.0;\n"
    "    if (u_rad > 0.5) {\n"
    "        vec2 pos = v_uv * u_size;\n"
    "        vec2 half_sz = u_size * 0.5;\n"
    "        vec2 q = abs(pos - half_sz) - (half_sz - vec2(u_rad));\n"
    "        float dist = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - u_rad;\n"
    "        a = clamp(0.5 - dist, 0.0, 1.0);\n"
    "    }\n"
    "    o_col = vec4(clamp(rgb, 0.0, 1.0) * a, a);\n"
    "}\n";

static const char *FS_UI =
    "#version 300 es\n"
    "precision mediump float;\n"
    "in vec2 v_uv;\n"
    "out vec4 o_col;\n"
    "uniform sampler2D s_ui;\n"
    "void main() {\n"
    "    o_col = texture(s_ui, v_uv);\n"
    "}\n";

static GLuint compile_shader(GLenum type, const char *src) {
    GLuint s = glCreateShader(type);
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char log[512];
        glGetShaderInfoLog(s, sizeof(log), NULL, log);
        fprintf(stderr, "quantize gl shader error: %s\n", log);
        glDeleteShader(s);
        return 0;
    }
    return s;
}

static GLuint link_program(const char *vs_src, const char *fs_src) {
    GLuint vs = compile_shader(GL_VERTEX_SHADER, vs_src);
    GLuint fs = compile_shader(GL_FRAGMENT_SHADER, fs_src);
    if (!vs || !fs) {
        if (vs) glDeleteShader(vs);
        if (fs) glDeleteShader(fs);
        return 0;
    }
    GLuint p = glCreateProgram();
    glAttachShader(p, vs);
    glAttachShader(p, fs);
    glLinkProgram(p);
    glDeleteShader(vs);
    glDeleteShader(fs);
    GLint ok = 0;
    glGetProgramiv(p, GL_LINK_STATUS, &ok);
    if (!ok) {
        char log[512];
        glGetProgramInfoLog(p, sizeof(log), NULL, log);
        fprintf(stderr, "quantize gl link error: %s\n", log);
        glDeleteProgram(p);
        return 0;
    }
    return p;
}

static GLuint make_tex(GLint filter) {
    GLuint t = 0;
    glGenTextures(1, &t);
    glBindTexture(GL_TEXTURE_2D, t);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    return t;
}

static int gl_init_common(OcGl *g, int w, int h) {
    g->win_w = w > 0 ? w : 1;
    g->win_h = h > 0 ? h : 1;

    eglSwapInterval(g->dpy, 0);

    glGenVertexArrays(1, &g->vao);
    g->prog_vid = link_program(VS_QUAD, FS_VID);
    g->prog_ui  = link_program(VS_QUAD, FS_UI);
    if (!g->prog_vid || !g->prog_ui) return -1;

    glUseProgram(g->prog_vid);
    glUniform1i(glGetUniformLocation(g->prog_vid, "s_y"),  0);
    glUniform1i(glGetUniformLocation(g->prog_vid, "s_uv"), 1);
    glUniform1i(glGetUniformLocation(g->prog_vid, "s_u"),  2);
    glUniform1i(glGetUniformLocation(g->prog_vid, "s_v"),  3);
    g->u_vid_rect  = glGetUniformLocation(g->prog_vid, "u_rect");
    g->u_vid_size  = glGetUniformLocation(g->prog_vid, "u_size");
    g->u_vid_rad   = glGetUniformLocation(g->prog_vid, "u_rad");
    g->u_vid_fmt   = glGetUniformLocation(g->prog_vid, "u_fmt");
    g->u_vid_full  = glGetUniformLocation(g->prog_vid, "u_full");
    g->u_vid_bt709 = glGetUniformLocation(g->prog_vid, "u_bt709");

    glUseProgram(g->prog_ui);
    glUniform1i(glGetUniformLocation(g->prog_ui, "s_ui"), 0);
    glUniform4f(glGetUniformLocation(g->prog_ui, "u_rect"), -1.0f, -1.0f, 1.0f, 1.0f);

    g->tex_y  = make_tex(GL_LINEAR);
    g->tex_uv = make_tex(GL_LINEAR);
    g->tex_u  = make_tex(GL_LINEAR);
    g->tex_v  = make_tex(GL_LINEAR);
    g->tex_ui = make_tex(GL_NEAREST);
    return 0;
}

static EGLDisplay get_platform_display(EGLenum platform, void *native_dpy) {
    PFNEGLGETPLATFORMDISPLAYEXTPROC get_plat =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (get_plat) {
        EGLDisplay d = get_plat(platform, native_dpy, NULL);
        if (d != EGL_NO_DISPLAY) return d;
    }
    return eglGetDisplay((EGLNativeDisplayType)native_dpy);
}

static int init_egl_context(OcGl *g) {
    EGLint maj = 0, min = 0;
    if (!eglInitialize(g->dpy, &maj, &min)) return -1;
    eglBindAPI(EGL_OPENGL_ES_API);

    static const EGLint cfg_attr[] = {
        EGL_SURFACE_TYPE, EGL_WINDOW_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES3_BIT,
        EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
        EGL_NONE
    };
    EGLint n = 0;
    if (!eglChooseConfig(g->dpy, cfg_attr, &g->cfg, 1, &n) || n < 1) return -1;

    static const EGLint ctx_attr[] = { EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE };
    g->ctx = eglCreateContext(g->dpy, g->cfg, EGL_NO_CONTEXT, ctx_attr);
    return g->ctx != EGL_NO_CONTEXT ? 0 : -1;
}

void oc_gl_destroy(OcGl *g);

OcGl *oc_gl_create_wayland(void *wl_display, void *wl_surface, int w, int h) {
    if (!wl_display || !wl_surface) return NULL;
    void *lib = dlopen("libwayland-egl.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!lib) return NULL;
    PfnWlEglWinCreate  fn_create  = (PfnWlEglWinCreate)dlsym(lib, "wl_egl_window_create");
    PfnWlEglWinResize  fn_resize  = (PfnWlEglWinResize)dlsym(lib, "wl_egl_window_resize");
    PfnWlEglWinDestroy fn_destroy = (PfnWlEglWinDestroy)dlsym(lib, "wl_egl_window_destroy");
    if (!fn_create || !fn_resize || !fn_destroy) { dlclose(lib); return NULL; }

    OcGl *g = calloc(1, sizeof(OcGl));
    if (!g) { dlclose(lib); return NULL; }
    g->wl_egl_lib = lib;
    g->wl_resize  = fn_resize;
    g->wl_destroy = fn_destroy;

    g->dpy = get_platform_display(EGL_PLATFORM_WAYLAND_KHR, wl_display);
    if (g->dpy == EGL_NO_DISPLAY || init_egl_context(g) < 0) { oc_gl_destroy(g); return NULL; }

    g->wl_egl_win = fn_create(wl_surface, w > 0 ? w : 1, h > 0 ? h : 1);
    if (!g->wl_egl_win) { oc_gl_destroy(g); return NULL; }

    g->surf = eglCreateWindowSurface(g->dpy, g->cfg, (EGLNativeWindowType)g->wl_egl_win, NULL);
    if (g->surf == EGL_NO_SURFACE || !eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx)) {
        oc_gl_destroy(g);
        return NULL;
    }
    if (gl_init_common(g, w, h) < 0) { oc_gl_destroy(g); return NULL; }
    return g;
}

OcGl *oc_gl_create_x11(void *x_display, unsigned long x_window, int w, int h) {
    if (!x_display || !x_window) return NULL;
    OcGl *g = calloc(1, sizeof(OcGl));
    if (!g) return NULL;

    g->dpy = get_platform_display(EGL_PLATFORM_X11_KHR, x_display);
    if (g->dpy == EGL_NO_DISPLAY || init_egl_context(g) < 0) { oc_gl_destroy(g); return NULL; }

    g->surf = eglCreateWindowSurface(g->dpy, g->cfg, (EGLNativeWindowType)x_window, NULL);
    if (g->surf == EGL_NO_SURFACE || !eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx)) {
        oc_gl_destroy(g);
        return NULL;
    }
    if (gl_init_common(g, w, h) < 0) { oc_gl_destroy(g); return NULL; }
    return g;
}

void oc_gl_resize(OcGl *g, int w, int h) {
    if (!g) return;
    if (w < 1) w = 1;
    if (h < 1) h = 1;
    if (g->win_w == w && g->win_h == h) return;
    g->win_w = w;
    g->win_h = h;
    if (g->wl_egl_win && g->wl_resize) {
        g->wl_resize(g->wl_egl_win, w, h, 0, 0);
    }
}

void oc_gl_upload_ui(OcGl *g, const uint8_t *rgba, uint32_t w, uint32_t h) {
    if (!g || !rgba || w == 0 || h == 0) return;
    eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx);
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, g->tex_ui);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
    if (g->ui_w != w || g->ui_h != h) {
        glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, (GLsizei)w, (GLsizei)h, 0, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
        g->ui_w = w;
        g->ui_h = h;
    } else {
        glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)w, (GLsizei)h, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
    }
}

void oc_gl_upload_video(
    OcGl *g, uint64_t serial, uint32_t w, uint32_t h, int fmt, int full_range, int bt709,
    const uint8_t *p0, int s0, const uint8_t *p1, int s1, const uint8_t *p2, int s2
) {
    if (!g || !p0 || w == 0 || h == 0) return;
    if (serial != 0 && serial == g->vid_serial && g->vid_w == w && g->vid_h == h && g->vid_fmt == fmt) {
        return; /* already uploaded this exact frame to VRAM */
    }
    eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx);
    int realloc_tex = (g->vid_w != w || g->vid_h != h || g->vid_fmt != fmt);
    uint32_t cw = (w + 1) / 2;
    uint32_t ch = (h + 1) / 2;

    glPixelStorei(GL_UNPACK_ALIGNMENT, 1);

    /* Plane 0: Y (GL_R8) */
    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, g->tex_y);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, s0);
    if (realloc_tex) {
        glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, (GLsizei)w, (GLsizei)h, 0, GL_RED, GL_UNSIGNED_BYTE, p0);
    } else {
        glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)w, (GLsizei)h, GL_RED, GL_UNSIGNED_BYTE, p0);
    }

    if (fmt == 1 && p1) {
        /* NV12 Plane 1: interleaved UV (GL_RG8, cw x ch) */
        glActiveTexture(GL_TEXTURE1);
        glBindTexture(GL_TEXTURE_2D, g->tex_uv);
        glPixelStorei(GL_UNPACK_ROW_LENGTH, s1 / 2);
        if (realloc_tex) {
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RG8, (GLsizei)cw, (GLsizei)ch, 0, GL_RG, GL_UNSIGNED_BYTE, p1);
        } else {
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)cw, (GLsizei)ch, GL_RG, GL_UNSIGNED_BYTE, p1);
        }
    } else if (fmt == 2 && p1 && p2) {
        /* YUV420P Planes 1 & 2: U & V (GL_R8, cw x ch) */
        glActiveTexture(GL_TEXTURE2);
        glBindTexture(GL_TEXTURE_2D, g->tex_u);
        glPixelStorei(GL_UNPACK_ROW_LENGTH, s1);
        if (realloc_tex) {
            glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, (GLsizei)cw, (GLsizei)ch, 0, GL_RED, GL_UNSIGNED_BYTE, p1);
        } else {
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)cw, (GLsizei)ch, GL_RED, GL_UNSIGNED_BYTE, p1);
        }
        glActiveTexture(GL_TEXTURE3);
        glBindTexture(GL_TEXTURE_2D, g->tex_v);
        glPixelStorei(GL_UNPACK_ROW_LENGTH, s2);
        if (realloc_tex) {
            glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, (GLsizei)cw, (GLsizei)ch, 0, GL_RED, GL_UNSIGNED_BYTE, p2);
        } else {
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)cw, (GLsizei)ch, GL_RED, GL_UNSIGNED_BYTE, p2);
        }
    }
    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);

    g->vid_w = w;
    g->vid_h = h;
    g->vid_fmt = fmt;
    g->vid_full = full_range;
    g->vid_bt709 = bt709;
    g->vid_serial = serial;
}

void oc_gl_clear_video(OcGl *g) {
    if (!g) return;
    g->vid_serial = 0;
    g->vid_w = 0;
    g->vid_h = 0;
}

void oc_gl_present(OcGl *g, int has_video, float vx, float vy, float vw, float vh, float vrad) {
    if (!g) return;
    eglMakeCurrent(g->dpy, g->surf, g->surf, g->ctx);
    glViewport(0, 0, g->win_w, g->win_h);
    glClearColor(8.0f / 255.0f, 8.0f / 255.0f, 8.0f / 255.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    glBindVertexArray(g->vao);

    if (has_video && g->vid_w > 0 && g->vid_h > 0 && vw > 1.0f && vh > 1.0f) {
        float fw = (float)g->win_w;
        float fh = (float)g->win_h;
        float x0 = (vx / fw) * 2.0f - 1.0f;
        float x1 = ((vx + vw) / fw) * 2.0f - 1.0f;
        float y_top = 1.0f - (vy / fh) * 2.0f;
        float y_bot = 1.0f - ((vy + vh) / fh) * 2.0f;

        glUseProgram(g->prog_vid);
        glUniform4f(g->u_vid_rect, x0, y_bot, x1, y_top);
        glUniform2f(g->u_vid_size, vw, vh);
        glUniform1f(g->u_vid_rad, vrad);
        glUniform1i(g->u_vid_fmt, g->vid_fmt);
        glUniform1i(g->u_vid_full, g->vid_full);
        glUniform1i(g->u_vid_bt709, g->vid_bt709);

        glActiveTexture(GL_TEXTURE0); glBindTexture(GL_TEXTURE_2D, g->tex_y);
        if (g->vid_fmt == 1) {
            glActiveTexture(GL_TEXTURE1); glBindTexture(GL_TEXTURE_2D, g->tex_uv);
        } else {
            glActiveTexture(GL_TEXTURE2); glBindTexture(GL_TEXTURE_2D, g->tex_u);
            glActiveTexture(GL_TEXTURE3); glBindTexture(GL_TEXTURE_2D, g->tex_v);
        }
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }

    if (g->ui_w > 0 && g->ui_h > 0) {
        glUseProgram(g->prog_ui);
        glActiveTexture(GL_TEXTURE0);
        glBindTexture(GL_TEXTURE_2D, g->tex_ui);
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }

    eglSwapBuffers(g->dpy, g->surf);
}

void oc_gl_destroy(OcGl *g) {
    if (!g) return;
    if (g->dpy != EGL_NO_DISPLAY) {
        eglMakeCurrent(g->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (g->surf != EGL_NO_SURFACE) eglDestroySurface(g->dpy, g->surf);
        if (g->ctx != EGL_NO_CONTEXT) eglDestroyContext(g->dpy, g->ctx);
        eglTerminate(g->dpy);
    }
    if (g->wl_egl_win && g->wl_destroy) g->wl_destroy(g->wl_egl_win);
    if (g->wl_egl_lib) dlclose(g->wl_egl_lib);
    free(g);
}
