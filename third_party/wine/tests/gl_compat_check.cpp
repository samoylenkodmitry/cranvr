// Checks cranvr's OpenGL patches on macOS Wine:
// Default mode (no arguments, CRANVR_GL_LEGACY unset):
// - a plain wglCreateContext gets a 3.2+ core profile context (patch 0010),
// - glGetString(GL_EXTENSIONS) lists promoted ARB extensions such as GL_ARB_texture_multisample
//   and glTexImage2DMultisample loads (patch 0011),
// - opengl32 compiles GLSL 1.10 including a parameter named "texture" (patch 0003),
// - named VAO+VBO, VAO 0 with client-side vertex arrays and client-side index arrays all draw on
//   the plain context without OpenGL errors (patch 0011),
// - a fixed-function glBegin call on the core context returns GL_INVALID_OPERATION and logs a hint
//   naming the "Legacy OpenGL (2.1)" setting (patch 0011),
// - an explicit request for OpenGL 3.2 with the compatibility profile (Earth VR) gets a core context
//   and draws GLSL 1.10 (patches 0002 and 0003),
// - glTexImage2D binds a winemetal IOSurface to GL_TEXTURE_RECTANGLE, a Y-flipped glBlitFramebuffer
//   from GL_SRGB8_ALPHA8 preserves raw bytes, and a shared WGL context on a second thread waits on
//   glFenceSync (patch 0012).
// Legacy mode (--legacy, with CRANVR_GL_LEGACY=1):
// - a plain wglCreateContext keeps legacy OpenGL 2.1 (patch 0010) and draws a quad with fixed-function
//   glMatrixMode / glBegin / glColor3ub / glVertex2f / glEnd.
//
// Usage: gl_compat_check.exe [--legacy]
// Prints "gl_compat_check: PASS" or "gl_compat_check: FAIL" with the reason.

#include <windows.h>
#include <GL/gl.h>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstring>

namespace {

typedef HGLRC(WINAPI *PFN_wglCreateContextAttribsARB)(HDC, HGLRC, const int *);
typedef void(APIENTRY *PFN_glGenObjects)(GLsizei, GLuint *);
typedef void(APIENTRY *PFN_glDeleteObjects)(GLsizei, const GLuint *);
typedef void(APIENTRY *PFN_glBindTarget)(GLenum, GLuint);
typedef void(APIENTRY *PFN_glFramebufferTexture2D)(GLenum, GLenum, GLenum, GLuint, GLint);
typedef GLenum(APIENTRY *PFN_glCheckFramebufferStatus)(GLenum);
typedef void(APIENTRY *PFN_glBlitFramebuffer)(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum);
typedef struct __GLsync *GLsync;
typedef GLsync(APIENTRY *PFN_glFenceSync)(GLenum, GLbitfield);
typedef GLenum(APIENTRY *PFN_glClientWaitSync)(GLsync, GLbitfield, uint64_t);
typedef void(APIENTRY *PFN_glDeleteSync)(GLsync);
typedef void(APIENTRY *PFN_glBindVertexArray)(GLuint);
typedef void(APIENTRY *PFN_glBufferData)(GLenum, ptrdiff_t, const void *, GLenum);
typedef void(APIENTRY *PFN_glVertexAttribPointer)(GLuint, GLint, GLenum, GLboolean, GLsizei, const void *);
typedef void(APIENTRY *PFN_glEnableVertexAttribArray)(GLuint);
typedef GLuint(APIENTRY *PFN_glCreateShader)(GLenum);
typedef void(APIENTRY *PFN_glShaderSource)(GLuint, GLsizei, const char *const *, const GLint *);
typedef void(APIENTRY *PFN_glCompileShader)(GLuint);
typedef void(APIENTRY *PFN_glGetShaderiv)(GLuint, GLenum, GLint *);
typedef void(APIENTRY *PFN_glGetShaderInfoLog)(GLuint, GLsizei, GLsizei *, char *);
typedef GLuint(APIENTRY *PFN_glCreateProgram)();
typedef void(APIENTRY *PFN_glAttachShader)(GLuint, GLuint);
typedef void(APIENTRY *PFN_glBindAttribLocation)(GLuint, GLuint, const char *);
typedef void(APIENTRY *PFN_glLinkProgram)(GLuint);
typedef void(APIENTRY *PFN_glGetProgramiv)(GLuint, GLenum, GLint *);
typedef void(APIENTRY *PFN_glUseProgram)(GLuint);

struct WmtTextureInfo {
    uint32_t pixelFormat, width, height, depth, arrayLength;
    uint32_t type : 8, mipmapLevelCount : 8, sampleCount : 8, usage : 8;
    uint64_t options;
    uint32_t reserved, machPort;
    uint64_t gpuResourceId;
};
static_assert(sizeof(WmtTextureInfo) == 48, "WMTTextureInfo of DXMT v0.80");
struct WmtOrigin { uint64_t x, y, z; };
struct WmtSize { uint64_t width, height, depth; };
struct WmtMemoryPointer { void *ptr; };

struct SharedSyncArgs {
    HGLRC share_context;
    PFN_wglCreateContextAttribsARB create_attribs;
    GLsync fence;
    GLint major;
    GLint minor;
    bool ok;
};

DWORD WINAPI wait_sync_thread(LPVOID param)
{
    auto *args = static_cast<SharedSyncArgs *>(param);
    WNDCLASSA wc{};
    wc.lpfnWndProc = DefWindowProcA;
    wc.hInstance = GetModuleHandleA(nullptr);
    wc.lpszClassName = "gl_compat_waiter";
    RegisterClassA(&wc);
    HWND hwnd = CreateWindowA("gl_compat_waiter", "gl_compat_waiter", WS_POPUP, 0, 0, 16, 16,
                              nullptr, nullptr, wc.hInstance, nullptr);
    HDC dc = hwnd ? GetDC(hwnd) : nullptr;
    if (!dc) return 0;
    PIXELFORMATDESCRIPTOR pfd{};
    pfd.nSize = sizeof(pfd);
    pfd.nVersion = 1;
    pfd.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
    pfd.iPixelType = PFD_TYPE_RGBA;
    pfd.cColorBits = 32;
    const int chosen = ChoosePixelFormat(dc, &pfd);
    HGLRC rc = nullptr;
    if (chosen && SetPixelFormat(dc, chosen, &pfd)) {
        const int attribs[] = {
            0x2091 /* WGL_CONTEXT_MAJOR_VERSION_ARB */, args->major,
            0x2092 /* WGL_CONTEXT_MINOR_VERSION_ARB */, args->minor,
            0x2094 /* WGL_CONTEXT_FLAGS_ARB */, 0x0002 /* WGL_CONTEXT_FORWARD_COMPATIBLE_BIT_ARB */,
            0x9126 /* WGL_CONTEXT_PROFILE_MASK_ARB */, 0x0001 /* WGL_CONTEXT_CORE_PROFILE_BIT_ARB */,
            0,
        };
        rc = args->create_attribs(dc, args->share_context, attribs);
    }
    if (rc && wglMakeCurrent(dc, rc)) {
        auto client_wait = reinterpret_cast<PFN_glClientWaitSync>(wglGetProcAddress("glClientWaitSync"));
        auto delete_sync = reinterpret_cast<PFN_glDeleteSync>(wglGetProcAddress("glDeleteSync"));
        if (client_wait && delete_sync) {
            const GLenum wait_res = client_wait(args->fence, 0x00000001 /* GL_SYNC_FLUSH_COMMANDS_BIT */, 2000000000ULL);
            args->ok = (wait_res == 0x911A /* GL_ALREADY_SIGNALED */ || wait_res == 0x911C /* GL_CONDITION_SATISFIED */);
            delete_sync(args->fence);
        }
        wglMakeCurrent(nullptr, nullptr);
    }
    if (rc) wglDeleteContext(rc);
    ReleaseDC(hwnd, dc);
    DestroyWindow(hwnd);
    return 0;
}

int fail(const char *what)
{
    std::printf("gl_compat_check: FAIL %s\n", what);
    return 1;
}

template <typename T> bool load(T &function, const char *name)
{
    function = reinterpret_cast<T>(wglGetProcAddress(name));
    if (!function) std::printf("gl_compat_check: no %s\n", name);
    return function != nullptr;
}

// Two strings with a length each and no terminating zero, as a game may pass them
const char vertex_head[] = "#version 110\nattribute vec2 aPosition;\n";
const char vertex_body[] = "varying vec2 vCoord;\nvoid main() { vCoord = aPosition * 0.5 + 0.5; gl_Position = vec4(aPosition, 0.0, 1.0); }\n";
const char fragment_source[] =
    "// a comment before the version\n"
    "#version 110\n"
    "uniform sampler2D uTexture;\n"
    "varying vec2 vCoord;\n"
    "vec4 sample_color(in sampler2D texture, in vec2 uv) { return texture2D(texture, uv); }\n"
    "void main() { gl_FragColor = sample_color(uTexture, vCoord); }\n";

int check_modern_path(const char *label)
{
    PFN_glGenObjects GenFramebuffers, GenVertexArrays, GenBuffers;
    PFN_glBindTarget BindFramebuffer, BindBuffer;
    PFN_glFramebufferTexture2D FramebufferTexture2D;
    PFN_glBindVertexArray BindVertexArray;
    PFN_glBufferData BufferData;
    PFN_glVertexAttribPointer VertexAttribPointer;
    PFN_glEnableVertexAttribArray EnableVertexAttribArray;
    PFN_glCreateShader CreateShader;
    PFN_glShaderSource ShaderSource;
    PFN_glCompileShader CompileShader;
    PFN_glGetShaderiv GetShaderiv;
    PFN_glGetShaderInfoLog GetShaderInfoLog;
    PFN_glCreateProgram CreateProgram;
    PFN_glAttachShader AttachShader;
    PFN_glBindAttribLocation BindAttribLocation;
    PFN_glLinkProgram LinkProgram;
    PFN_glGetProgramiv GetProgramiv;
    PFN_glUseProgram UseProgram;
    if (!load(GenFramebuffers, "glGenFramebuffers") || !load(GenVertexArrays, "glGenVertexArrays") || !load(GenBuffers, "glGenBuffers")
        || !load(BindFramebuffer, "glBindFramebuffer") || !load(BindBuffer, "glBindBuffer")
        || !load(FramebufferTexture2D, "glFramebufferTexture2D") || !load(BindVertexArray, "glBindVertexArray")
        || !load(BufferData, "glBufferData") || !load(VertexAttribPointer, "glVertexAttribPointer")
        || !load(EnableVertexAttribArray, "glEnableVertexAttribArray") || !load(CreateShader, "glCreateShader")
        || !load(ShaderSource, "glShaderSource") || !load(CompileShader, "glCompileShader") || !load(GetShaderiv, "glGetShaderiv")
        || !load(GetShaderInfoLog, "glGetShaderInfoLog") || !load(CreateProgram, "glCreateProgram")
        || !load(AttachShader, "glAttachShader") || !load(BindAttribLocation, "glBindAttribLocation")
        || !load(LinkProgram, "glLinkProgram") || !load(GetProgramiv, "glGetProgramiv") || !load(UseProgram, "glUseProgram"))
        return fail("a function is missing");

    const auto compile = [&](GLenum type, GLsizei count, const char *const *strings, const GLint *lengths) -> GLuint {
        const GLuint shader = CreateShader(type);
        ShaderSource(shader, count, strings, lengths);
        CompileShader(shader);
        GLint ok = 0;
        GetShaderiv(shader, 0x8B81 /* GL_COMPILE_STATUS */, &ok);
        if (!ok) {
            char log[1024] = {};
            GetShaderInfoLog(shader, sizeof(log), nullptr, log);
            std::printf("gl_compat_check: %s\n", log);
            return 0;
        }
        return shader;
    };
    const char *vertex_strings[] = { vertex_head, vertex_body };
    const GLint vertex_lengths[] = { static_cast<GLint>(sizeof(vertex_head) - 1), static_cast<GLint>(sizeof(vertex_body) - 1) };
    const char *fragment_strings[] = { fragment_source };
    const GLuint vertex = compile(0x8B31 /* GL_VERTEX_SHADER */, 2, vertex_strings, vertex_lengths);
    const GLuint fragment = compile(0x8B30 /* GL_FRAGMENT_SHADER */, 1, fragment_strings, nullptr);
    if (!vertex || !fragment) return fail("a shader of GLSL 1.10 does not compile");
    const GLuint program = CreateProgram();
    AttachShader(program, vertex);
    AttachShader(program, fragment);
    BindAttribLocation(program, 0, "aPosition");
    LinkProgram(program);
    GLint linked = 0;
    GetProgramiv(program, 0x8B82 /* GL_LINK_STATUS */, &linked);
    if (!linked) return fail("the program of GLSL 1.10 does not link");

    // An orange texture of one pixel to sample, a 64x64 target and a quad over all of it
    const unsigned char orange[4] = { 230, 128, 26, 255 };
    GLuint textures[2];
    glGenTextures(2, textures);
    glBindTexture(GL_TEXTURE_2D, textures[0]);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexImage2D(GL_TEXTURE_2D, 0, 0x8058 /* GL_RGBA8 */, 1, 1, 0, GL_RGBA, GL_UNSIGNED_BYTE, orange);
    glBindTexture(GL_TEXTURE_2D, textures[1]);
    glTexImage2D(GL_TEXTURE_2D, 0, 0x8058, 64, 64, 0, GL_RGBA, GL_UNSIGNED_BYTE, nullptr);
    GLuint framebuffer, vao, buffer;
    GenFramebuffers(1, &framebuffer);
    BindFramebuffer(0x8D40 /* GL_FRAMEBUFFER */, framebuffer);
    FramebufferTexture2D(0x8D40, 0x8CE0 /* GL_COLOR_ATTACHMENT0 */, GL_TEXTURE_2D, textures[1], 0);
    const float quad[] = { -1, -1, 1, -1, -1, 1, 1, 1 };
    GenVertexArrays(1, &vao);
    BindVertexArray(vao);
    GenBuffers(1, &buffer);
    BindBuffer(0x8892 /* GL_ARRAY_BUFFER */, buffer);
    BufferData(0x8892, sizeof(quad), quad, 0x88E4 /* GL_STATIC_DRAW */);
    VertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, nullptr);
    EnableVertexAttribArray(0);
    glBindTexture(GL_TEXTURE_2D, textures[0]);
    UseProgram(program);
    glViewport(0, 0, 64, 64);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    unsigned char pixel[4] = {};
    glReadPixels(32, 32, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel);
    GLenum error = glGetError();
    std::printf("gl_compat_check: [%s] VAO+VBO quad middle is %u %u %u, GL error 0x%x\n",
                label, pixel[0], pixel[1], pixel[2], error);
    if (error != GL_NO_ERROR) return fail("a GL error on VAO+VBO draw");
    if (pixel[0] != orange[0] || pixel[1] != orange[1] || pixel[2] != orange[2])
        return fail("the VAO+VBO quad does not have the texture's color");

    // Patch 0011: VAO 0 with client-side vertex array (glDrawArrays) and client-side index array (glDrawElements)
    BindVertexArray(0);
    GLint bound_vao = -1;
    glGetIntegerv(0x85B5 /* GL_VERTEX_ARRAY_BINDING */, &bound_vao);
    if (bound_vao != 0) return fail("GL_VERTEX_ARRAY_BINDING did not report 0 after glBindVertexArray(0)");
    BindBuffer(0x8892 /* GL_ARRAY_BUFFER */, 0);
    EnableVertexAttribArray(0);
    VertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, quad);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    unsigned char client_pixel[4] = {};
    glReadPixels(32, 32, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, client_pixel);
    error = glGetError();
    std::printf("gl_compat_check: [%s] VAO 0 client DrawArrays middle is %u %u %u, GL error 0x%x\n",
                label, client_pixel[0], client_pixel[1], client_pixel[2], error);
    if (error != GL_NO_ERROR) return fail("a GL error on VAO 0 client DrawArrays");
    if (client_pixel[0] != orange[0] || client_pixel[1] != orange[1] || client_pixel[2] != orange[2])
        return fail("the VAO 0 client DrawArrays quad does not have the texture's color");

    const unsigned short quad_indices[6] = { 0, 1, 2, 2, 1, 3 };
    BindBuffer(0x8893 /* GL_ELEMENT_ARRAY_BUFFER */, 0);
    glClear(GL_COLOR_BUFFER_BIT);
    glDrawElements(GL_TRIANGLES, 6, GL_UNSIGNED_SHORT, quad_indices);
    unsigned char elem_pixel[4] = {};
    glReadPixels(32, 32, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, elem_pixel);
    error = glGetError();
    std::printf("gl_compat_check: [%s] VAO 0 client DrawElements middle is %u %u %u, GL error 0x%x\n",
                label, elem_pixel[0], elem_pixel[1], elem_pixel[2], error);
    if (error != GL_NO_ERROR) return fail("a GL error on VAO 0 client DrawElements");
    if (elem_pixel[0] != orange[0] || elem_pixel[1] != orange[1] || elem_pixel[2] != orange[2])
        return fail("the VAO 0 client DrawElements quad does not have the texture's color");
    return 0;
}

int check_iosurface_blit_and_sync(HGLRC context, PFN_wglCreateContextAttribsARB create_attribs, const char *label)
{
    HMODULE metal = LoadLibraryA("winemetal.dll");
    if (!metal) return fail("winemetal.dll missing for IOSurface check");
    auto copy_devices = reinterpret_cast<uint64_t (*)()>(reinterpret_cast<void *>(GetProcAddress(metal, "WMTCopyAllDevices")));
    auto array_obj = reinterpret_cast<uint64_t (*)(uint64_t, uint64_t)>(reinterpret_cast<void *>(GetProcAddress(metal, "NSArray_object")));
    auto new_tex = reinterpret_cast<uint64_t (*)(uint64_t, WmtTextureInfo *)>(
        reinterpret_cast<void *>(GetProcAddress(metal, "MTLDevice_newTextureFromIOSurface")));
    auto replace_region = reinterpret_cast<void (*)(uint64_t, WmtOrigin, WmtSize, uint64_t, uint64_t, WmtMemoryPointer, uint64_t, uint64_t)>(
        reinterpret_cast<void *>(GetProcAddress(metal, "MTLTexture_replaceRegion")));
    auto release_obj = reinterpret_cast<void (*)(uint64_t)>(reinterpret_cast<void *>(GetProcAddress(metal, "NSObject_release")));
    if (!copy_devices || !array_obj || !new_tex || !replace_region || !release_obj)
        return fail("winemetal.dll exports missing for IOSurface check");

    PFN_glGenObjects GenFramebuffers = nullptr;
    PFN_glDeleteObjects DeleteFramebuffers = nullptr;
    PFN_glBindTarget BindFramebuffer = nullptr;
    PFN_glFramebufferTexture2D FramebufferTexture2D = nullptr;
    PFN_glCheckFramebufferStatus CheckFramebufferStatus = nullptr;
    PFN_glBlitFramebuffer BlitFramebuffer = nullptr;
    PFN_glFenceSync FenceSync = nullptr;
    if (!load(GenFramebuffers, "glGenFramebuffers") || !load(DeleteFramebuffers, "glDeleteFramebuffers")
        || !load(BindFramebuffer, "glBindFramebuffer") || !load(FramebufferTexture2D, "glFramebufferTexture2D")
        || !load(CheckFramebufferStatus, "glCheckFramebufferStatus") || !load(BlitFramebuffer, "glBlitFramebuffer")
        || !load(FenceSync, "glFenceSync"))
        return fail("GL framebuffer or sync functions missing");

    constexpr uint32_t kSide = 64;
    WmtTextureInfo info{};
    info.pixelFormat = 80; // BGRA8Unorm
    info.width = kSide;
    info.height = kSide;
    info.depth = 1;
    info.arrayLength = 1;
    info.type = 2; // 2D
    info.mipmapLevelCount = 1;
    info.sampleCount = 1;
    info.usage = 1 | 4 | 16; // shader read, render target, pixel format view
    const uint64_t devices = copy_devices();
    const uint64_t mtl_tex = devices ? new_tex(array_obj(devices, 0), &info) : 0;
    if (!mtl_tex || !info.reserved) return fail("MTLDevice_newTextureFromIOSurface failed");

    // Metal top-down rows: top half (y 0..31) RGB (0x11, 0x22, 0x33), bottom half RGB (0x44, 0x55, 0x66)
    static uint32_t metal_pixels[kSide * kSide];
    for (uint32_t y = 0; y < kSide; ++y) {
        const uint32_t bgra = y < kSide / 2 ? 0xff112233u : 0xff445566u;
        for (uint32_t x = 0; x < kSide; ++x) metal_pixels[y * kSide + x] = bgra;
    }
    replace_region(mtl_tex, { 0, 0, 0 }, { kSide, kSide, 1 }, 0, 0, { metal_pixels }, kSide * 4, 0);

    GLuint io_tex = 0, src_tex = 0, fbos[2] = {};
    glGenTextures(1, &io_tex);
    glBindTexture(0x84F5 /* GL_TEXTURE_RECTANGLE */, io_tex);
    glTexImage2D(0x84F5, 0, GL_RGBA, kSide, kSide, 0, 0x494F5352u, 0x4352414Eu,
                 reinterpret_cast<const void *>(static_cast<uintptr_t>(info.reserved)));
    if (glGetError() != GL_NO_ERROR) return fail("glTexImage2D IOSurface binding returned GL error");

    GenFramebuffers(2, fbos);
    BindFramebuffer(0x8D40 /* GL_FRAMEBUFFER */, fbos[0]);
    FramebufferTexture2D(0x8D40, 0x8CE0 /* GL_COLOR_ATTACHMENT0 */, 0x84F5, io_tex, 0);
    if (CheckFramebufferStatus(0x8D40) != 0x8CD5 /* GL_FRAMEBUFFER_COMPLETE */)
        return fail("IOSurface GL_TEXTURE_RECTANGLE framebuffer incomplete");

    unsigned char top_read[4] = {}, bot_read[4] = {};
    glReadPixels(32, 8, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, top_read);
    glReadPixels(32, 56, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, bot_read);
    if (glGetError() != GL_NO_ERROR) return fail("glReadPixels from IOSurface failed");
    if (top_read[0] != 0x11 || top_read[1] != 0x22 || top_read[2] != 0x33
        || bot_read[0] != 0x44 || bot_read[1] != 0x55 || bot_read[2] != 0x66) {
        std::printf("gl_compat_check: [%s] IOSurface readback y8=(%u,%u,%u) y56=(%u,%u,%u)\n",
                    label, top_read[0], top_read[1], top_read[2], bot_read[0], bot_read[1], bot_read[2]);
        return fail("GL_TEXTURE_RECTANGLE did not read the Metal IOSurface pixels");
    }

    // Blit a GL_SRGB8_ALPHA8 GL_TEXTURE_2D with Y-flip and GL_FRAMEBUFFER_SRGB disabled: raw bytes stay intact.
    static unsigned char srgb_pixels[kSide * kSide * 4];
    for (uint32_t y = 0; y < kSide; ++y) {
        // GL row 0 is visual bottom, row 63 is visual top.
        const unsigned char r = y >= kSide / 2 ? 50 : 200;
        const unsigned char g = y >= kSide / 2 ? 200 : 50;
        const unsigned char b = y >= kSide / 2 ? 127 : 90;
        for (uint32_t x = 0; x < kSide; ++x) {
            unsigned char *p = &srgb_pixels[(y * kSide + x) * 4];
            p[0] = r; p[1] = g; p[2] = b; p[3] = 255;
        }
    }
    glGenTextures(1, &src_tex);
    glBindTexture(GL_TEXTURE_2D, src_tex);
    glTexImage2D(GL_TEXTURE_2D, 0, 0x8C43 /* GL_SRGB8_ALPHA8 */, kSide, kSide, 0, GL_RGBA, GL_UNSIGNED_BYTE, srgb_pixels);
    BindFramebuffer(0x8CA8 /* GL_READ_FRAMEBUFFER */, fbos[1]);
    FramebufferTexture2D(0x8CA8, 0x8CE0, GL_TEXTURE_2D, src_tex, 0);
    BindFramebuffer(0x8CA9 /* GL_DRAW_FRAMEBUFFER */, fbos[0]);
    glDisable(0x8DB9 /* GL_FRAMEBUFFER_SRGB */);
    glDisable(GL_SCISSOR_TEST);
    BlitFramebuffer(0, 0, kSide, kSide, 0, kSide, kSide, 0, GL_COLOR_BUFFER_BIT, GL_NEAREST);
    GLsync fence = FenceSync(0x9117 /* GL_SYNC_GPU_COMMANDS_COMPLETE */, 0);
    glFlush();
    if (!fence || glGetError() != GL_NO_ERROR) return fail("IOSurface Y-flip blit or glFenceSync failed");

    GLint major = 3, minor = 2;
    glGetIntegerv(0x821B /* GL_MAJOR_VERSION */, &major);
    glGetIntegerv(0x821C /* GL_MINOR_VERSION */, &minor);
    SharedSyncArgs args{ context, create_attribs, fence, major, minor, false };
    HANDLE thread = CreateThread(nullptr, 0, wait_sync_thread, &args, 0, nullptr);
    if (!thread) return fail("CreateThread for shared GLsync waiter failed");
    WaitForSingleObject(thread, 5000);
    CloseHandle(thread);
    if (!args.ok) return fail("shared WGL context glClientWaitSync failed");

    BindFramebuffer(0x8D40, fbos[0]);
    glReadPixels(32, 8, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, top_read);
    glReadPixels(32, 56, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, bot_read);
    std::printf("gl_compat_check: [%s] IOSurface %u blit y8=(%u,%u,%u) y56=(%u,%u,%u)\n",
                label, info.reserved, top_read[0], top_read[1], top_read[2], bot_read[0], bot_read[1], bot_read[2]);
    DeleteFramebuffers(2, fbos);
    glDeleteTextures(1, &src_tex);
    glDeleteTextures(1, &io_tex);
    release_obj(mtl_tex);
    release_obj(devices);
    if (top_read[0] != 50 || top_read[1] != 200 || top_read[2] != 127
        || bot_read[0] != 200 || bot_read[1] != 50 || bot_read[2] != 90)
        return fail("IOSurface Y-flip blit corrupted colors or orientation");
    return 0;
}

int check_legacy_path(HDC dc)
{
    HGLRC context = wglCreateContext(dc);
    if (!context || !wglMakeCurrent(dc, context)) return fail("no legacy context");
    const char *ver = reinterpret_cast<const char *>(glGetString(GL_VERSION));
    std::printf("gl_compat_check: legacy %s\n", ver ? ver : "<null>");
    if (!ver || ver[0] != '2') return fail("CRANVR_GL_LEGACY=1 did not return legacy OpenGL 2.1");

    PFN_glGenObjects GenFramebuffers = nullptr;
    PFN_glBindTarget BindFramebuffer = nullptr;
    PFN_glFramebufferTexture2D FramebufferTexture2D = nullptr;
    if ((!load(GenFramebuffers, "glGenFramebuffers") && !load(GenFramebuffers, "glGenFramebuffersEXT"))
        || (!load(BindFramebuffer, "glBindFramebuffer") && !load(BindFramebuffer, "glBindFramebufferEXT"))
        || (!load(FramebufferTexture2D, "glFramebufferTexture2D") && !load(FramebufferTexture2D, "glFramebufferTexture2DEXT")))
        return fail("framebuffer object functions missing in legacy OpenGL 2.1");

    GLuint target = 0, framebuffer = 0;
    glGenTextures(1, &target);
    glBindTexture(GL_TEXTURE_2D, target);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, 64, 64, 0, GL_RGBA, GL_UNSIGNED_BYTE, nullptr);
    GenFramebuffers(1, &framebuffer);
    BindFramebuffer(0x8D40 /* GL_FRAMEBUFFER_EXT */, framebuffer);
    FramebufferTexture2D(0x8D40, 0x8CE0 /* GL_COLOR_ATTACHMENT0_EXT */, GL_TEXTURE_2D, target, 0);

    glViewport(0, 0, 64, 64);
    glMatrixMode(GL_PROJECTION);
    glLoadIdentity();
    glMatrixMode(GL_MODELVIEW);
    glLoadIdentity();
    glDisable(GL_TEXTURE_2D);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    const unsigned char orange[3] = { 230, 128, 26 };
    glBegin(GL_QUADS);
    glColor3ub(orange[0], orange[1], orange[2]);
    glVertex2f(-1.0f, -1.0f);
    glVertex2f(1.0f, -1.0f);
    glVertex2f(1.0f, 1.0f);
    glVertex2f(-1.0f, 1.0f);
    glEnd();
    unsigned char pixel[4] = {};
    glReadPixels(32, 32, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel);
    const GLenum error = glGetError();
    std::printf("gl_compat_check: legacy glBegin quad middle is %u %u %u, GL error 0x%x\n",
                pixel[0], pixel[1], pixel[2], error);
    wglMakeCurrent(nullptr, nullptr);
    wglDeleteContext(context);
    if (error != GL_NO_ERROR) return fail("a GL error on legacy glBegin draw");
    if (pixel[0] != orange[0] || pixel[1] != orange[1] || pixel[2] != orange[2])
        return fail("the legacy glBegin quad does not have the expected color");
    std::printf("gl_compat_check: PASS\n");
    return 0;
}

} // namespace

int main(int argc, char **argv)
{
    const bool legacy_mode = argc > 1 && std::strcmp(argv[1], "--legacy") == 0;
    WNDCLASSA window_class{};
    window_class.lpfnWndProc = DefWindowProcA;
    window_class.hInstance = GetModuleHandleA(nullptr);
    window_class.lpszClassName = "gl_compat_check";
    RegisterClassA(&window_class);
    HWND window = CreateWindowA("gl_compat_check", "gl_compat_check", WS_OVERLAPPEDWINDOW, 0, 0, 64, 64, nullptr, nullptr,
                                window_class.hInstance, nullptr);
    HDC dc = window ? GetDC(window) : nullptr;
    if (!dc) return fail("no window");
    PIXELFORMATDESCRIPTOR format{};
    format.nSize = sizeof(format);
    format.nVersion = 1;
    format.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
    format.iPixelType = PFD_TYPE_RGBA;
    format.cColorBits = 32;
    const int chosen = ChoosePixelFormat(dc, &format);
    if (!chosen || !SetPixelFormat(dc, chosen, &format)) return fail("no pixel format");

    if (legacy_mode) {
        const int rc = check_legacy_path(dc);
        ReleaseDC(window, dc);
        DestroyWindow(window);
        return rc;
    }

    HGLRC first = wglCreateContext(dc);
    if (!first || !wglMakeCurrent(dc, first)) return fail("no first context");
    // Patch 0010: a plain wglCreateContext gets a 3.2+ core context on macOS instead of legacy 2.1.
    const char *default_ver = reinterpret_cast<const char *>(glGetString(GL_VERSION));
    if (!default_ver || default_ver[0] < '3') return fail("default wglCreateContext returned OpenGL < 3.0");
    // Patch 0011: glGetString(GL_EXTENSIONS) works in core profile and includes core-promoted ARB extensions.
    const char *exts = reinterpret_cast<const char *>(glGetString(GL_EXTENSIONS));
    if (!exts || !std::strstr(exts, "GL_ARB_texture_multisample"))
        return fail("glGetString(GL_EXTENSIONS) missing GL_ARB_texture_multisample in core profile");
    if (glGetError() != GL_NO_ERROR) return fail("glGetString(GL_EXTENSIONS) left a GL error");
    if (!wglGetProcAddress("glTexImage2DMultisample")) return fail("no glTexImage2DMultisample");
    std::printf("gl_compat_check: default %s, GLSL %s\n", default_ver,
                reinterpret_cast<const char *>(glGetString(0x8B8C /* GL_SHADING_LANGUAGE_VERSION */)));
    if (check_modern_path("default") != 0) return 1;

    // A fixed-function call in the core profile returns GL_INVALID_OPERATION and logs a hint naming the setting.
    glBegin(GL_TRIANGLES);
    glEnd();
    if (glGetError() != GL_INVALID_OPERATION) return fail("glBegin in core profile did not return GL_INVALID_OPERATION");
    while (glGetError() != GL_NO_ERROR) {}

    auto create = reinterpret_cast<PFN_wglCreateContextAttribsARB>(wglGetProcAddress("wglCreateContextAttribsARB"));
    if (!create) return fail("no wglCreateContextAttribsARB");
    if (check_iosurface_blit_and_sync(first, create, "default") != 0) return 1;
    // WGL_CONTEXT_MAJOR_VERSION_ARB 3, WGL_CONTEXT_MINOR_VERSION_ARB 2, WGL_CONTEXT_FLAGS_ARB 0,
    // WGL_CONTEXT_PROFILE_MASK_ARB WGL_CONTEXT_COMPATIBILITY_PROFILE_BIT_ARB: the attributes of Earth VR
    const int attributes[] = { 0x2091, 3, 0x2092, 2, 0x2094, 0, 0x9126, 2, 0 };
    HGLRC context = create(dc, nullptr, attributes);
    wglMakeCurrent(nullptr, nullptr);
    wglDeleteContext(first);
    if (!context) return fail("no context of OpenGL 3.2 with the compatibility profile");
    if (!wglMakeCurrent(dc, context)) return fail("the context does not become current");
    std::printf("gl_compat_check: compat %s, GLSL %s\n",
                reinterpret_cast<const char *>(glGetString(GL_VERSION)),
                reinterpret_cast<const char *>(glGetString(0x8B8C /* GL_SHADING_LANGUAGE_VERSION */)));
    int rc = check_modern_path("compat");
    if (rc == 0) rc = check_iosurface_blit_and_sync(context, create, "compat");
    wglMakeCurrent(nullptr, nullptr);
    wglDeleteContext(context);
    ReleaseDC(window, dc);
    DestroyWindow(window);
    if (rc != 0) return rc;
    std::printf("gl_compat_check: PASS\n");
    return 0;
}
