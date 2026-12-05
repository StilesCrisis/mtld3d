/*
 * d3d9metal: mtld3d's Direct3D 9 on Metal, presenting into a host's own layers.
 *
 * libd3d9metal.dylib (`make native-host`) is the native library NATIVE.md
 * describes, built to present into a CAMetalLayer the host owns rather than an
 * NSView subview of its own. The host installs its callbacks once with
 * d3d9metal_init, then creates interfaces with d3d9metal_Direct3DCreate9 (or
 * Direct3DCreate9, also exported) and calls them through the ordinary d3d9.h
 * vtables. Everything NATIVE.md says of the library holds, except where this
 * header says otherwise.
 *
 * ABI. Every COM method is a C function pointer in the object's vtable, taking
 * the object first; on arm64 the D3D9 calling convention is the C one. An
 * HWND is the host's own opaque pointer: the layer never dereferences it and
 * only hands it back to metal_layer.
 *
 * Memory. alloc_app is the library's Lock memory source, as if passed to
 * mtld3d_set_lock_memory_source (NATIVE.md, "Lock memory", says what it is
 * asked for: power-of-two blocks of 16 MiB or more, never handed back). Every
 * pointer the layer hands the application to dereference (the pBits of a
 * LockRect or LockBox, the data of a vertex or index buffer Lock) points into
 * such a block. COM objects, vtables and the layer's private storage come from
 * the layer's own allocator. Pointers
 * the application passes in (out-params, arrays, the data of
 * SetVertexShaderConstantF, ...) are dereferenced as plain host pointers for
 * the duration of the call, with no alignment assumed.
 *
 * Threads. A device created with D3DCREATE_MULTITHREADED may be called from
 * any thread; otherwise from one thread at a time, as D3D9 requires. No call
 * needs the main thread: the layer configures the CAMetalLayer on the calling
 * thread inside its own CATransaction, and acquires and presents drawables on
 * a presenter thread of its own. The host keeps the layer alive, and attached
 * to the window it renders into, for as long as a device presents into it.
 * Calls that wait (Present under backpressure or a frame-latency bound, a
 * read-back such as GetRenderTargetData or a Lock of a GPU-written resource,
 * Reset, the device's last Release, query polls with D3DGETDATA_FLUSH) wait
 * between blocking_begin and blocking_end on the calling thread; the pair
 * brackets every crossing into the Metal runtime, so it is also called around
 * calls that do not wait, and does not nest. The layer's own threads read and
 * write alloc_app memory at any time (uploads of unlocked data, read-back
 * results), so that memory stays mapped, at the same address, for the process.
 * The CAMetalLayer's drawableSize is set by the layer, to the layer's bounds
 * times its contentsScale; a back buffer of another size is resampled into it.
 *
 * Pacing. A present with any interval but D3DPRESENT_INTERVAL_IMMEDIATE turns
 * the layer's displaySyncEnabled on, so each frame goes out on a display
 * refresh and Present waits on the display's cadence (the frame-latency
 * bound); IMMEDIATE turns it off. The display's refresh rate is the host's to
 * choose (a ProMotion panel varies it unless something holds it).
 * IDirect3DSwapChain9Ex::GetPresentStats reports the last present the
 * display showed, timed by performance_counter.
 */
#ifndef D3D9METAL_H
#define D3D9METAL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* One display mode the adapter reports. A refresh rate of 0 reads as 60 Hz. */
typedef struct D3D9MetalDisplayMode {
    uint32_t width;
    uint32_t height;
    uint32_t refresh_hz;
} D3D9MetalDisplayMode;

typedef struct D3D9MetalHost {
    /* sizeof(D3D9MetalHost) as the host was built; fields past it read as absent. */
    uint32_t size;
    /* Passed back as the first argument of every callback. */
    void *user;
    /*
     * The CAMetalLayer behind hwnd, and the size in pixels a back buffer of
     * the window's default size has (what GetClientRect reports). NULL when
     * there is none. Required. Called from any thread, including during
     * CreateDevice and Reset.
     */
    void *(*metal_layer)(void *user, void *hwnd, uint32_t *width, uint32_t *height);
    /*
     * Memory the application may dereference: the Lock memory source, size
     * bytes at align (size equals align, a power of two of 16 MiB or more).
     * NULL refuses. Optional: NULL keeps Lock memory on the library's own
     * allocator. Called on a host thread inside a call into the library.
     */
    void *(*alloc_app)(void *user, size_t size, size_t align);
    /* Kept for the table's layout; the library never hands Lock memory back. */
    void (*free_app)(void *user, void *ptr, size_t size);
    /* Around every wait the layer makes on an application thread. May be NULL. */
    void (*blocking_begin)(void *user);
    void (*blocking_end)(void *user);
    /* Reported in D3DADAPTER_IDENTIFIER9; 0 keeps the layer's own value. */
    uint16_t vendor_id, device_id;
    /* Directory for the shader cache; NULL for the executable's directory. */
    const char *cache_dir;
    /*
     * Optional, absent from a struct whose size stops before them: the
     * display modes the adapter enumerates, the first being the current one.
     * NULL or 0 for 1920x1080 at 60 Hz alone. Kept valid by the host for the
     * life of the process.
     */
    const D3D9MetalDisplayMode *modes;
    uint32_t mode_count;
    /*
     * Optional: the application's QueryPerformanceCounter reading at
     * media_time, a time on CACurrentMediaTime's clock (the presentedTime of
     * a drawable), for D3DPRESENTSTATS::SyncQPCTime. NULL leaves that time 0.
     * Called from a thread Metal runs presented handlers on.
     */
    uint64_t (*performance_counter)(void *user, double media_time);
    /*
     * Optional: nonzero while the key with Windows virtual-key code vkey is
     * held, what GetAsyncKeyState reports to the layer. The layer reads only
     * its frame-dump chord (Ctrl+Shift+P, docs/ARCHITECTURE.md), once a
     * Present. NULL reads every key as up. Called from the thread calling
     * Present.
     */
    int32_t (*key_down)(void *user, int32_t vkey);
} D3D9MetalHost;

/* d3d9metal_init results. */
#define D3D9METAL_OK 0
#define D3D9METAL_E_NULL (-1)         /* host is NULL */
#define D3D9METAL_E_INVALID (-2)      /* size too small, or a required callback is NULL */
#define D3D9METAL_E_ALREADY (-3)      /* already initialised; the first table stays */

/*
 * Install the host's callbacks for the rest of the process. The struct is
 * copied; cache_dir and modes are not and stay the host's. Call once, before
 * the first Direct3DCreate9, from any thread. 0 on success.
 */
int d3d9metal_init(const D3D9MetalHost *host);

/*
 * Direct3DCreate9: an IDirect3D9*, or NULL before d3d9metal_init. The same
 * function is exported as Direct3DCreate9 (and Direct3DCreate9Ex), for a port
 * that links d3d9.h directly.
 */
void *d3d9metal_Direct3DCreate9(unsigned sdk_version);

/*
 * Direct3DCreate8: an IDirect3D8*, or NULL before d3d9metal_init. Direct3D 8
 * runs on this library's Direct3D 9: each D3D8 object wraps a D3D9 one and
 * converts each call into it (the D3D8 interfaces of d3d8.h, at native
 * pointer size, as NATIVE.md lays out). Also exported as Direct3DCreate8.
 */
void *d3d9metal_Direct3DCreate8(unsigned sdk_version);

/*
 * The IDirect3DDevice9 a D3D8 device runs on, AddRef'd into *out: the device
 * whose Present, overlay and pacing serve the D3D8 one. The two share one
 * reference count. D3DERR_INVALIDCALL (0x8876086C) for a NULL out, and with
 * *out NULL for a device8 that is no D3D8 device of this library.
 */
int32_t d3d9metal_d3d8_device9(void *device8, void **out);

/* Which call a present-parameters hook runs around. */
enum {
    D3D9METAL_CREATE_DEVICE = 0,               /* CreateDevice, CreateDeviceEx */
    D3D9METAL_RESET = 1,                       /* Reset, ResetEx */
    D3D9METAL_CREATE_ADDITIONAL_SWAP_CHAIN = 2 /* CreateAdditionalSwapChain */
};

/*
 * A hook on the present parameters of every device and swap chain made or
 * reset, those the Direct3D 8 layer makes on Direct3D 9 included:
 * hook(user, kind, device, pp, focus, mode, after) runs on the calling thread
 * with after 0 just before the call, where the host may change *pp
 * (a D3DPRESENT_PARAMETERS) and replace *mode, and with after 1 just after it
 * returns, where the host puts back what it changed in *pp: what the call
 * reports back to the game is read from *pp then.
 *
 * kind is one of the values above. device is the IDirect3DDevice9 the call is
 * on (for a D3D8 game, the one under its D3D8 device), NULL for CreateDevice.
 * focus is the focus window CreateDevice was given, and for the others the
 * device's. mode is NULL for the calls without a display mode; for
 * CreateDeviceEx and ResetEx it is the address of their D3DDISPLAYMODEEX
 * pointer, which may itself be NULL, and the call goes on with whatever *mode
 * holds after the after = 0 call (a windowed Ex call needs NULL). For the calls
 * on a device the hook runs inside the device's lock, so it must not call into
 * the device it is told about. Not called for NULL parameters. Process-wide;
 * a NULL hook removes it.
 */
typedef void (*D3D9MetalPresentParamsHook)(void *user, int32_t kind, void *device, void *pp,
                                           void *focus, void **mode, int32_t after);
void d3d9metal_set_present_params_hook(D3D9MetalPresentParamsHook hook, void *user);

/*
 * The priority of the threads that produce frames (the encoder, submit and
 * presenter threads): non-zero for high, the user-interactive QoS class, the
 * last to be held off a core (macOS still picks the cores); 0 for normal, the
 * default class. Call it before creating a device: each of those threads
 * takes the choice when it starts.
 */
void d3d9metal_set_frame_thread_priority(unsigned high);

/*
 * The host's present clock: the host returns each Present on a clock of its
 * own, at num / den nanoseconds a tick (den 0: none, the default), and the
 * library presents for it: presents on a queue of their own reading a copy of
 * each frame, the display showing the newest finished frame,
 * and no frame-latency wait in Present. Call it before creating a device; a
 * device made before keeps presenting as it did.
 */
void d3d9metal_set_present_clock(uint64_t num, uint64_t den);

/*
 * When the calling thread's next Present shows its frame, under the host's
 * present clock: mach_absolute_time in nanoseconds (the base of
 * CACurrentMediaTime). The frame is presented at that time (presentDrawable
 * atTime:) rather than as soon as it is finished, so which display refresh
 * shows it follows the host's schedule. 0, or no call, shows it when finished.
 */
void d3d9metal_present_at(uint64_t host_time_ns);

/* What the display did with a frame the host named a time for. */
typedef struct D3D9MetalShown {
    uint64_t present_at_ns; /* the time d3d9metal_present_at named */
    double presented_s;     /* presentedTime (CACurrentMediaTime seconds); 0: not shown */
} D3D9MetalShown;

/*
 * Moves up to cap records, oldest first, into out and returns how many. The
 * library keeps the last 4096 the host has not taken.
 */
uint32_t d3d9metal_take_presented(D3D9MetalShown *out, uint32_t cap);

/*
 * The host's overlay: draw(user, command_buffer, texture) runs on the presenter
 * thread for every frame presented, after the frame is scaled onto the
 * drawable and before its presentDrawable. command_buffer is the frame's
 * id<MTLCommandBuffer>, texture the drawable's id<MTLTexture>, at the size the
 * screen shows and in the layer's pixel format (BGRA8Unorm; the host's layer
 * stays SDR). The texture is framebuffer-only: the host draws
 * with a render pass that loads it. So a host's own interface is drawn at the
 * screen's resolution rather than into the game's back buffer. A NULL draw
 * removes it; either can happen at any time.
 */
typedef void (*D3D9MetalOverlay)(void *user, void *command_buffer, void *texture);
void d3d9metal_set_overlay(D3D9MetalOverlay draw, void *user);

#ifdef __cplusplus
}
#endif

#endif /* D3D9METAL_H */
