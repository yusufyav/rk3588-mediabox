/* YuTube RK3588: the window never claims to be opaque while the video is on a plane.
 *
 * Loaded into yutube-desktop only (LD_PRELOAD in mediabox-yutube; the application drops the
 * variable before WebKit starts its processes). GTK marks the whole window opaque because its
 * background covers it, and sends that with every change of its own opaque rectangle. Weston
 * then scans the window out in an opaque format (XBGR8888), and the video plane under the
 * page's transparent hole is hidden. Every wl_surface.set_opaque_region (opcode 4) goes out
 * with a null region instead: the window is blended by the display controller, with its alpha.
 * wp_viewport.set_source is sent unset (see below).
 *
 * wl_proxy_marshal_flags is variadic; on AArch64 Linux variadic integer arguments are passed
 * exactly like fixed ones (x0-x7, then 8-byte stack slots), so the arguments are taken as
 * fixed words and passed on unchanged. No request has more than eight arguments.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <string.h>

struct wl_proxy;
typedef uintptr_t W;
typedef struct wl_proxy *(*marshal_fn) (struct wl_proxy *, uint32_t, const void *, uint32_t,
    uint32_t, ...);

typedef const char *(*class_fn) (struct wl_proxy *);

static marshal_fn real;
static class_fn get_class;

struct wl_proxy *
wl_proxy_marshal_flags (struct wl_proxy *proxy, uint32_t opcode, const void *interface,
    uint32_t version, uint32_t flags, W a0, W a1, W a2, W a3, W a4, W a5, W a6, W a7)
{
  if (!real) {
    real = (marshal_fn) dlsym (RTLD_NEXT, "wl_proxy_marshal_flags");
    get_class = (class_fn) dlsym (RTLD_NEXT, "wl_proxy_get_class");
  }
  if ((opcode == 4 || opcode == 1) && interface == NULL && get_class) {
    const char *c = get_class (proxy);
    if (c && opcode == 4 && strcmp (c, "wl_surface") == 0)
      a0 = 0;
    /* wp_viewport.set_source: always the whole buffer (-1 x4 unsets the source). The only
     * viewports here are the video plane's, which shows whole frames; GTK 4.18 sometimes
     * sends a source a fraction past the buffer after a resize, and Weston ends the client
     * for it (measured: wp_viewport error 2 after full-screen switches). */
    if (c && opcode == 1 && strcmp (c, "wp_viewport") == 0)
      a0 = a1 = a2 = a3 = (W) (uint32_t) (-256);
  }
  return real (proxy, opcode, interface, version, flags, a0, a1, a2, a3, a4, a5, a6, a7);
}
