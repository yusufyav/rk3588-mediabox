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
 *  - Image reuse: every video frame reaches Weston as a new wl_buffer of one of MPP's few
 *    buffers, and Weston imports each as a new EGLImage, which maps the 6 MB buffer into the
 *    GPU's MMU again (measured on the Plus: kbase_mmu_* the largest part of Weston's CPU
 *    while a video plays). Images of the same dma-buf (same inode, same layout) are shared,
 *    counted, and kept for reuse after their last destroy, up to CACHE_IDLE of them.
 *
 * Everything else goes to Mali unchanged.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>

#define FOURCC(a, b, c, d) ((uint32_t) (a) | ((uint32_t) (b) << 8) | ((uint32_t) (c) << 16) | ((uint32_t) (d) << 24))

typedef const char *(*query_string_fn) (EGLDisplay, EGLint);
typedef __eglMustCastToProperFunctionPointerType (*get_proc_fn) (const char *);
typedef EGLBoolean (*query_mods_fn) (EGLDisplay, EGLint, EGLint, EGLuint64KHR *, EGLBoolean *, EGLint *);
typedef EGLImageKHR (*create_image_khr_fn) (EGLDisplay, EGLContext, EGLenum, EGLClientBuffer, const EGLint *);
typedef EGLBoolean (*destroy_image_khr_fn) (EGLDisplay, EGLImageKHR);
static destroy_image_khr_fn real_destroy_image_khr;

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

#define CACHE_SIZE 128
#define CACHE_IDLE 64
#define KEY_WORDS 40

typedef struct
{
  EGLImageKHR img;
  EGLDisplay dpy;
  dev_t dev;
  ino_t ino;
  EGLint key[KEY_WORDS];        /* the attributes, with fds left out */
  int refs;
  unsigned long idle_since;
} CacheEntry;

static CacheEntry cache[CACHE_SIZE];
static unsigned long tick, hits, misses, skipped;

static void
cache_stats (void)
{
  if (getenv ("YUTUBE_EGLDEV_DEBUG") && (hits + misses + skipped) % 300 == 0)
    fprintf (stderr, "egldev: image cache hits %lu misses %lu not cacheable %lu\n", hits,
        misses, skipped);
}

/* The dma-buf behind the image and its layout; 0 when this is not a cacheable import. */
static int
image_key (const EGLint * attribs, struct stat *st, EGLint key[KEY_WORDS])
{
  int fd = -1, k = 0;
  memset (key, 0, sizeof (EGLint) * KEY_WORDS);
  for (int i = 0; attribs[i] != EGL_NONE; i += 2) {
    EGLint a = attribs[i], v = attribs[i + 1];
    if (a == EGL_DMA_BUF_PLANE0_FD_EXT)
      fd = v;
    else if (a == EGL_DMA_BUF_PLANE1_FD_EXT || a == EGL_DMA_BUF_PLANE2_FD_EXT
        || a == EGL_DMA_BUF_PLANE3_FD_EXT) {
      /* planes from another dma-buf: not cached */
      struct stat o, p;
      if (fd < 0 || fstat (fd, &o) || fstat (v, &p) || o.st_ino != p.st_ino)
        return 0;
      continue;
    }
    if (k + 2 > KEY_WORDS)
      return 0;
    key[k++] = a;
    key[k++] = v;
  }
  return fd >= 0 && fstat (fd, st) == 0;
}

static void
cache_trim (void)
{
  int idle = 0;
  for (int i = 0; i < CACHE_SIZE; i++)
    if (cache[i].img && cache[i].refs == 0)
      idle++;
  while (idle > CACHE_IDLE) {
    int old = -1;
    for (int i = 0; i < CACHE_SIZE; i++)
      if (cache[i].img && cache[i].refs == 0
          && (old < 0 || cache[i].idle_since < cache[old].idle_since))
        old = i;
    if (old < 0)
      return;
    real_destroy_image_khr (cache[old].dpy, cache[old].img);
    memset (&cache[old], 0, sizeof cache[old]);
    idle--;
  }
}

static EGLImageKHR create_image_uncached (EGLDisplay, EGLContext, EGLenum, EGLClientBuffer,
    const EGLint *);

static EGLImageKHR
yt_create_image_khr (EGLDisplay dpy, EGLContext ctx, EGLenum target,
    EGLClientBuffer buf, const EGLint * attribs)
{
  struct stat st;
  EGLint key[KEY_WORDS];
  if (target != EGL_LINUX_DMA_BUF_EXT || !attribs || !real_destroy_image_khr
      || !image_key (attribs, &st, key)) {
    skipped++;
    cache_stats ();
    return create_image_uncached (dpy, ctx, target, buf, attribs);
  }
  for (int i = 0; i < CACHE_SIZE; i++) {
    CacheEntry *e = &cache[i];
    if (e->img && e->dpy == dpy && e->dev == st.st_dev && e->ino == st.st_ino
        && !memcmp (e->key, key, sizeof key)) {
      e->refs++;
      hits++;
      cache_stats ();
      return e->img;
    }
  }
  EGLImageKHR img = create_image_uncached (dpy, ctx, target, buf, attribs);
  misses++;
  cache_stats ();
  if (img == EGL_NO_IMAGE_KHR)
    return img;
  for (int i = 0; i < CACHE_SIZE; i++) {
    if (!cache[i].img) {
      cache[i] = (CacheEntry) {.img = img,.dpy = dpy,.dev = st.st_dev,.ino = st.st_ino,
      .refs = 1 };
      memcpy (cache[i].key, key, sizeof key);
      break;
    }
  }
  return img;
}

static EGLBoolean
yt_destroy_image_khr (EGLDisplay dpy, EGLImageKHR img)
{
  for (int i = 0; i < CACHE_SIZE; i++) {
    if (cache[i].img == img && cache[i].dpy == dpy) {
      if (cache[i].refs > 0 && --cache[i].refs == 0) {
        cache[i].idle_since = ++tick;
        cache_trim ();
      }
      return EGL_TRUE;
    }
  }
  return real_destroy_image_khr (dpy, img);
}

static EGLImageKHR
create_image_uncached (EGLDisplay dpy, EGLContext ctx, EGLenum target,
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
    if (!real_destroy_image_khr)
      real_destroy_image_khr = (destroy_image_khr_fn) real_get_proc ("eglDestroyImageKHR");
    return (__eglMustCastToProperFunctionPointerType) yt_create_image_khr;
  }
  if (!strcmp (name, "eglDestroyImageKHR")) {
    real_destroy_image_khr = (destroy_image_khr_fn) f;
    return (__eglMustCastToProperFunctionPointerType) yt_destroy_image_khr;
  }
  return f;
}
