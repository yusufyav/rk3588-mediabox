/* YuTube RK3588: what Weston needs from Mali's EGL to take MPP frames as dma-bufs.
 *
 * Loaded into Weston only (LD_PRELOAD in mediabox-yutube). Mali g24p0 lacks two things
 * Weston 14 relies on:
 *
 *  - EGL_EXT_device_query: without it Weston has no DRM device, creates no dma-buf feedback
 *    and offers zwp_linux_dmabuf_v1 version 3. GTK binds only version 4 and newer, so it
 *    cannot hand Weston a dma-buf at all. Here the display's device answers with the
 *    rockchip-drm render node (YUTUBE_EGL_RENDER_NODE, default /dev/dri/renderD128).
 *  - NV12 with the LINEAR modifier: Mali lists only its AFBC modifiers for NV12 and refuses an
 *    image import that names LINEAR, though it imports the same buffer without a modifier.
 *    LINEAR is added to the NV12/NV16 lists (external only), and an import that names
 *    LINEAR is retried without the modifier. KMS takes the buffer with its real, explicit
 *    modifier, which is what lets Weston put it on a plane.
 *
 * Everything else goes to Mali unchanged.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>

#define FOURCC(a, b, c, d) ((uint32_t) (a) | ((uint32_t) (b) << 8) | ((uint32_t) (c) << 16) | ((uint32_t) (d) << 24))

typedef const char *(*query_string_fn) (EGLDisplay, EGLint);
typedef __eglMustCastToProperFunctionPointerType (*get_proc_fn) (const char *);
typedef EGLBoolean (*query_mods_fn) (EGLDisplay, EGLint, EGLint, EGLuint64KHR *, EGLBoolean *, EGLint *);
typedef EGLImageKHR (*create_image_khr_fn) (EGLDisplay, EGLContext, EGLenum, EGLClientBuffer, const EGLint *);

static query_string_fn real_query_string;
static get_proc_fn real_get_proc;
static query_mods_fn real_query_mods;
static create_image_khr_fn real_create_image_khr;
static int fake_device;

/* Weston's GL renderer is a module that brings libEGL in with dlopen, so Mali is not in the
 * global scope RTLD_NEXT searches: it is opened here by name (the same, single copy). */
static void *
egl (void)
{
  static void *h;
  if (!h)
    h = dlopen ("libEGL.so.1", RTLD_NOW | RTLD_GLOBAL);
  return h;
}

static void
init (void)
{
  if (!real_query_string && egl ())
    real_query_string = (query_string_fn) dlsym (egl (), "eglQueryString");
  if (!real_get_proc && egl ())
    real_get_proc = (get_proc_fn) dlsym (egl (), "eglGetProcAddress");
}

const char *
eglQueryString (EGLDisplay dpy, EGLint name)
{
  static char *client;
  init ();
  if (!real_query_string)
    return NULL;
  const char *s = real_query_string (dpy, name);
  if (dpy != EGL_NO_DISPLAY || name != EGL_EXTENSIONS || !s)
    return s;
  if (!client && asprintf (&client, "%s EGL_EXT_device_base EGL_EXT_device_query", s) < 0)
    client = NULL;
  return client ? client : s;
}

static EGLBoolean
yt_query_display_attrib (EGLDisplay dpy, EGLint attribute, EGLAttrib * value)
{
  (void) dpy;
  if (attribute != EGL_DEVICE_EXT || !value)
    return EGL_FALSE;
  *value = (EGLAttrib) & fake_device;
  return EGL_TRUE;
}

static const char *
yt_query_device_string (EGLDeviceEXT dev, EGLint name)
{
  if (dev != (EGLDeviceEXT) & fake_device)
    return NULL;
  if (name == EGL_EXTENSIONS)
    return "EGL_EXT_device_drm_render_node";
  if (name == EGL_DRM_RENDER_NODE_FILE_EXT) {
    const char *n = getenv ("YUTUBE_EGL_RENDER_NODE");
    return n && *n ? n : "/dev/dri/renderD128";
  }
  return NULL;
}

static int
linear_is_added (EGLint format)
{
  return (uint32_t) format == FOURCC ('N', 'V', '1', '2')
      || (uint32_t) format == FOURCC ('N', 'V', '1', '6');
}

static EGLBoolean
yt_query_mods (EGLDisplay dpy, EGLint format, EGLint max, EGLuint64KHR * mods,
    EGLBoolean * external, EGLint * num)
{
  EGLint n = 0;
  if (!real_query_mods (dpy, format, 0, NULL, NULL, &n))
    return EGL_FALSE;
  int add = linear_is_added (format);
  if (add && mods) {
    EGLuint64KHR tmp[64];
    EGLBoolean ext[64];
    EGLint got = 0;
    if (n > 64)
      n = 64;
    if (!real_query_mods (dpy, format, n, tmp, ext, &got))
      return EGL_FALSE;
    for (EGLint i = 0; i < got; i++)
      if (tmp[i] == 0)
        add = 0;
    EGLint k = 0;
    for (EGLint i = 0; i < got && k < max; i++, k++) {
      mods[k] = tmp[i];
      if (external)
        external[k] = ext[i];
    }
    if (add && k < max) {
      mods[k] = 0;              /* DRM_FORMAT_MOD_LINEAR */
      if (external)
        external[k] = EGL_TRUE;
      k++;
    }
    *num = k;
    return EGL_TRUE;
  }
  if (!mods) {
    *num = n + (add ? 1 : 0);
    return EGL_TRUE;
  }
  return real_query_mods (dpy, format, max, mods, external, num);
}

static EGLImageKHR
yt_create_image_khr (EGLDisplay dpy, EGLContext ctx, EGLenum target,
    EGLClientBuffer buf, const EGLint * attribs)
{
  EGLImageKHR img = real_create_image_khr (dpy, ctx, target, buf, attribs);
  if (img != EGL_NO_IMAGE_KHR || target != EGL_LINUX_DMA_BUF_EXT || !attribs)
    return img;
  /* Retry a LINEAR import without the modifier. */
  EGLint out[128];
  int j = 0, linear = 0;
  for (int i = 0; attribs[i] != EGL_NONE && j < 124; i += 2) {
    EGLint k = attribs[i], v = attribs[i + 1];
    switch (k) {
      case EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT:
      case EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT:
      case EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT:
      case EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT:
      case EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT:
      case EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT:
      case EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT:
      case EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT:
        if (v != 0)
          return img;
        linear = 1;
        continue;
      default:
        out[j++] = k;
        out[j++] = v;
    }
  }
  if (!linear)
    return img;
  out[j] = EGL_NONE;
  return real_create_image_khr (dpy, ctx, target, buf, out);
}

__eglMustCastToProperFunctionPointerType
eglGetProcAddress (const char *name)
{
  init ();
  if (!name || !real_get_proc)
    return NULL;
  if (!strcmp (name, "eglQueryDisplayAttribEXT"))
    return (__eglMustCastToProperFunctionPointerType) yt_query_display_attrib;
  if (!strcmp (name, "eglQueryDeviceStringEXT"))
    return (__eglMustCastToProperFunctionPointerType) yt_query_device_string;
  __eglMustCastToProperFunctionPointerType f = real_get_proc (name);
  if (!f)
    return f;
  if (!strcmp (name, "eglQueryDmaBufModifiersEXT")) {
    real_query_mods = (query_mods_fn) f;
    return (__eglMustCastToProperFunctionPointerType) yt_query_mods;
  }
  if (!strcmp (name, "eglCreateImageKHR")) {
    real_create_image_khr = (create_image_khr_fn) f;
    return (__eglMustCastToProperFunctionPointerType) yt_create_image_khr;
  }
  return f;
}
