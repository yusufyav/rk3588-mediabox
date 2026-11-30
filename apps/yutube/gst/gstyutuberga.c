/* YuTube RK3588: mppvideodec çıkışını RGA3 ile çizim boyutunda BGRx kareye çevirir.
 *
 * WebKit (GTK, GPU'suz) video karesini Skia ile işlemcide ölçekleyerek çizer; RK3588'de bu,
 * YouTube oynatmasında web sürecinin en büyük işlemci kalemi (bilerp_clamp_8888). Bu eklenti
 * kareyi RGA3 ile <video> öğesinin ekrandaki boyutuna ölçekler ve WebKit'in istediği BGRx
 * biçimine çevirir; WebKit kareyi ölçeklemeden kopyalar, videoconvert geçişli kalır.
 *
 * Öğeler:
 *   yutubergaconvert  NV12/NV16 → BGRx (RGA3). Diğer biçimler dokunulmadan geçer.
 *   yutubemppdec      mppvideodec ! yutubergaconvert; mppvideodec'ten yüksek öncelikli çözücü.
 *
 * Hedef boyut: YUTUBE_VIDEO_BOX ortam değişkenindeki dosya ("<genişlik> <yükseklik>", aygıt
 * pikseli). Uygulama dosyayı <video> öğesinin boyutu değişince yazar. Dosya yoksa kare kendi
 * boyutunda yalnız RGB'ye çevrilir.
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>
#include <linux/dma-heap.h>

#include <gst/gst.h>
#include <gst/allocators/allocators.h>
#include <gst/base/gstbasetransform.h>
#include <gst/video/video.h>

#include "im2d.h"

GST_DEBUG_CATEGORY_STATIC (yt_debug);
#define GST_CAT_DEFAULT yt_debug

static gboolean yt_log;

/* ---------- dma-heap ayırıcı (önbellekli "system" yığını) ---------- */

typedef struct
{
  GstDmaBufAllocator parent;
  int heap;
} YtHeapAllocator;

typedef struct
{
  GstDmaBufAllocatorClass parent_class;
} YtHeapAllocatorClass;

GType yt_heap_allocator_get_type (void);
G_DEFINE_TYPE (YtHeapAllocator, yt_heap_allocator, GST_TYPE_DMABUF_ALLOCATOR);

static GstMemory *
yt_heap_alloc (GstAllocator * a, gsize size, GstAllocationParams * params)
{
  YtHeapAllocator *h = (YtHeapAllocator *) a;
  struct dma_heap_allocation_data d = { 0 };
  if (h->heap < 0)
    return NULL;
  d.len = GST_ROUND_UP_N (size, 4096);
  d.fd_flags = O_RDWR | O_CLOEXEC;
  if (ioctl (h->heap, DMA_HEAP_IOCTL_ALLOC, &d) < 0) {
    GST_ERROR_OBJECT (a, "dma-heap ayırma başarısız: %s", g_strerror (errno));
    return NULL;
  }
  return gst_dmabuf_allocator_alloc (a, d.fd, size);
}

static void
yt_heap_allocator_finalize (GObject * o)
{
  YtHeapAllocator *h = (YtHeapAllocator *) o;
  if (h->heap >= 0)
    close (h->heap);
  G_OBJECT_CLASS (yt_heap_allocator_parent_class)->finalize (o);
}

static void
yt_heap_allocator_class_init (YtHeapAllocatorClass * k)
{
  GST_ALLOCATOR_CLASS (k)->alloc = yt_heap_alloc;
  G_OBJECT_CLASS (k)->finalize = yt_heap_allocator_finalize;
}

static void
yt_heap_allocator_init (YtHeapAllocator * h)
{
  h->heap = open ("/dev/dma_heap/system", O_RDWR | O_CLOEXEC);
  GST_OBJECT_FLAG_UNSET (h, GST_ALLOCATOR_FLAG_CUSTOM_ALLOC);
}

/* ---------- yutubergaconvert ---------- */

typedef struct
{
  GstBaseTransform parent;
  GstVideoInfo in, out;
  gboolean convert;
  int rga_in, csc;
  gchar *box_path;
  gint64 box_next;
  struct timespec box_mtime;
  gint bw, bh;
  gboolean meta_ok;
  GstAllocator *heap;
  guint64 frames;
  gint64 rga_us;
  gboolean off;
  guint64 win_in, win_out;
  gint64 win_start, win_rga;
} YtRga;

typedef struct
{
  GstBaseTransformClass parent_class;
} YtRgaClass;

GType yt_rga_get_type (void);
G_DEFINE_TYPE (YtRga, yt_rga, GST_TYPE_BASE_TRANSFORM);

#define RGA_IN_FORMATS "{ NV12, NV16 }"
#define RGB_OUT_FORMATS "{ BGRx, BGRA }"

static GstStaticPadTemplate yt_rga_sink_tmpl = GST_STATIC_PAD_TEMPLATE ("sink",
    GST_PAD_SINK, GST_PAD_ALWAYS, GST_STATIC_CAPS ("video/x-raw"));
static GstStaticPadTemplate yt_rga_src_tmpl = GST_STATIC_PAD_TEMPLATE ("src",
    GST_PAD_SRC, GST_PAD_ALWAYS, GST_STATIC_CAPS ("video/x-raw"));

static gboolean
fmt_is (const gchar * f, const gchar * a, const gchar * b)
{
  return f && (g_str_equal (f, a) || g_str_equal (f, b));
}

/* Yapının biçim alanı (dize ya da liste) a/b'den birini içeriyor mu; geri kalanlar ayrı. */
static void
split_formats (const GstStructure * s, const gchar * a, const gchar * b,
    gboolean * has, GValue * rest)
{
  const GValue *v = gst_structure_get_value (s, "format");
  *has = FALSE;
  g_value_init (rest, GST_TYPE_LIST);
  if (!v) {
    *has = TRUE;
    return;
  }
  if (G_VALUE_HOLDS_STRING (v)) {
    if (fmt_is (g_value_get_string (v), a, b))
      *has = TRUE;
    else
      gst_value_list_append_value (rest, v);
    return;
  }
  if (GST_VALUE_HOLDS_LIST (v)) {
    for (guint i = 0; i < gst_value_list_get_size (v); i++) {
      const GValue *x = gst_value_list_get_value (v, i);
      if (G_VALUE_HOLDS_STRING (x) && fmt_is (g_value_get_string (x), a, b))
        *has = TRUE;
      else
        gst_value_list_append_value (rest, x);
    }
  }
}

static GstCaps *
yt_rga_transform_caps (GstBaseTransform * t, GstPadDirection dir,
    GstCaps * caps, GstCaps * filter)
{
  if (((YtRga *) t)->off)
    return filter ? gst_caps_intersect_full (filter, caps, GST_CAPS_INTERSECT_FIRST)
        : gst_caps_ref (caps);
  GstCaps *res = gst_caps_new_empty ();
  for (guint i = 0; i < gst_caps_get_size (caps); i++) {
    const GstStructure *s = gst_caps_get_structure (caps, i);
    GstCapsFeatures *f = gst_caps_get_features (caps, i);
    gboolean sys = gst_caps_features_is_equal (f, GST_CAPS_FEATURES_MEMORY_SYSTEM_MEMORY)
        || gst_caps_features_is_any (f);
    gboolean has;
    GValue rest = G_VALUE_INIT;
    if (dir == GST_PAD_SINK)
      split_formats (s, "NV12", "NV16", &has, &rest);
    else
      split_formats (s, "BGRx", "BGRA", &has, &rest);
    if (has && sys) {
      GstStructure *n = gst_structure_copy (s);
      GValue l = G_VALUE_INIT, x = G_VALUE_INIT;
      g_value_init (&l, GST_TYPE_LIST);
      g_value_init (&x, G_TYPE_STRING);
      if (dir == GST_PAD_SINK) {
        g_value_set_string (&x, "BGRx");
        gst_value_list_append_value (&l, &x);
        g_value_set_string (&x, "BGRA");
        gst_value_list_append_value (&l, &x);
      } else {
        g_value_set_string (&x, "NV12");
        gst_value_list_append_value (&l, &x);
        g_value_set_string (&x, "NV16");
        gst_value_list_append_value (&l, &x);
      }
      gst_structure_take_value (n, "format", &l);
      g_value_unset (&x);
      gst_structure_set (n, "width", GST_TYPE_INT_RANGE, 1, G_MAXINT,
          "height", GST_TYPE_INT_RANGE, 1, G_MAXINT, NULL);
      gst_structure_remove_fields (n, "colorimetry", "chroma-site",
          "pixel-aspect-ratio", NULL);
      gst_caps_append_structure (res, n);
    }
    /* Dönüştürülemeyen biçimler (ör. 10 bit) ve sistem belleği dışı yapılar olduğu gibi geçer. */
    if (!sys) {
      gst_caps_append_structure_full (res, gst_structure_copy (s),
          gst_caps_features_copy (f));
    } else if (gst_value_list_get_size (&rest) > 0) {
      GstStructure *n = gst_structure_copy (s);
      if (gst_value_list_get_size (&rest) == 1)
        gst_structure_set_value (n, "format", gst_value_list_get_value (&rest, 0));
      else
        gst_structure_set_value (n, "format", &rest);
      gst_caps_append_structure (res, n);
    }
    g_value_unset (&rest);
  }
  if (filter) {
    GstCaps *r = gst_caps_intersect_full (filter, res, GST_CAPS_INTERSECT_FIRST);
    gst_caps_unref (res);
    res = r;
  }
  return res;
}

static void
yt_rga_read_box (YtRga * self, gboolean force)
{
  struct stat st;
  gint64 now = g_get_monotonic_time ();
  if (!self->box_path || (!force && now < self->box_next))
    return;
  self->box_next = now + 250 * 1000;
  if (stat (self->box_path, &st) != 0)
    return;
  if (!force && st.st_mtim.tv_sec == self->box_mtime.tv_sec
      && st.st_mtim.tv_nsec == self->box_mtime.tv_nsec)
    return;
  self->box_mtime = st.st_mtim;
  FILE *fp = fopen (self->box_path, "r");
  int w = 0, h = 0;
  if (!fp)
    return;
  if (fscanf (fp, "%d %d", &w, &h) != 2)
    w = h = 0;
  fclose (fp);
  if (w < 16 || h < 16 || w > 8192 || h > 8192)
    w = h = 0;
  if (w != self->bw || h != self->bh) {
    self->bw = w;
    self->bh = h;
    if (yt_log)
      g_printerr ("[yutube-rga] kutu %dx%d\n", w, h);
    if (!force)
      gst_base_transform_reconfigure_src (GST_BASE_TRANSFORM (self));
  }
}

/* Kaynağın görüntü boyutunu (PAR dahil) kutuya sığdır. Kutu en-boy oranı ≤%1 farklıysa
 * çıktı tam kutu boyutudur: WebKit kareyi 1:1 kopyalar. */
static void
yt_rga_target (YtRga * self, int w, int h, int pn, int pd, int *ow, int *oh)
{
  double dw = pd > 0 ? (double) w * pn / pd : w, dh = h;
  int bw = self->bw, bh = self->bh;
  *ow = (int) (dw + 0.5);
  *oh = h;
  if (bw > 0 && bh > 0) {
    double sa = dw / dh, ba = (double) bw / bh;
    if (ba / sa > 0.99 && ba / sa < 1.01) {
      *ow = bw;
      *oh = bh;
    } else if (ba > sa) {
      *oh = bh;
      *ow = (int) (bh * sa + 0.5);
    } else {
      *ow = bw;
      *oh = (int) (bw / sa + 0.5);
    }
    /* RGA3 ölçek aralığı 1/8–8. */
    if (*ow > w * 8 || *oh > h * 8 || *ow * 8 < w || *oh * 8 < h) {
      *ow = (int) (dw + 0.5);
      *oh = h;
    }
  }
  if (*ow < 68 || *oh < 2) {
    *ow = (int) (dw + 0.5);
    *oh = h;
  }
  if (!self->meta_ok)
    *ow &= ~3;
}

static GstCaps *
yt_rga_fixate_caps (GstBaseTransform * t, GstPadDirection dir, GstCaps * caps,
    GstCaps * othercaps)
{
  YtRga *self = (YtRga *) t;
  othercaps = gst_caps_make_writable (othercaps);
  if (dir != GST_PAD_SINK)
    return gst_caps_fixate (othercaps);
  GstStructure *in = gst_caps_get_structure (caps, 0);
  const gchar *f = gst_structure_get_string (in, "format");
  /* Dönüştürülebilir girişte yalnız RGB yapıları kalsın; aksi halde geçiş. */
  gboolean conv = fmt_is (f, "NV12", "NV16");
  GstCaps *keep = gst_caps_new_empty ();
  for (guint i = 0; i < gst_caps_get_size (othercaps); i++) {
    GstStructure *s = gst_caps_get_structure (othercaps, i);
    const GValue *fv = gst_structure_get_value (s, "format");
    gboolean rgb = FALSE;
    if (fv && G_VALUE_HOLDS_STRING (fv))
      rgb = fmt_is (g_value_get_string (fv), "BGRx", "BGRA");
    else if (fv && GST_VALUE_HOLDS_LIST (fv))
      for (guint j = 0; j < gst_value_list_get_size (fv); j++) {
        const GValue *x = gst_value_list_get_value (fv, j);
        if (G_VALUE_HOLDS_STRING (x) && fmt_is (g_value_get_string (x), "BGRx", "BGRA"))
          rgb = TRUE;
      }
    if (rgb == conv)
      gst_caps_append_structure_full (keep, gst_structure_copy (s),
          gst_caps_features_copy (gst_caps_get_features (othercaps, i)));
  }
  if (gst_caps_is_empty (keep)) {
    gst_caps_unref (keep);
    return gst_caps_fixate (othercaps);
  }
  gst_caps_unref (othercaps);
  othercaps = gst_caps_truncate (keep);
  GstStructure *o = gst_caps_get_structure (othercaps, 0);
  int w = 0, h = 0, pn = 1, pd = 1, ow, oh, fn, fd;
  gst_structure_get_int (in, "width", &w);
  gst_structure_get_int (in, "height", &h);
  gst_structure_get_fraction (in, "pixel-aspect-ratio", &pn, &pd);
  if (conv) {
    yt_rga_read_box (self, TRUE);
    yt_rga_target (self, w, h, pn, pd, &ow, &oh);
    gst_structure_fixate_field_string (o, "format", "BGRx");
    gst_structure_fixate_field_nearest_int (o, "width", ow);
    gst_structure_fixate_field_nearest_int (o, "height", oh);
    if (gst_structure_has_field (o, "pixel-aspect-ratio"))
      gst_structure_fixate_field_nearest_fraction (o, "pixel-aspect-ratio", 1, 1);
    else
      gst_structure_set (o, "pixel-aspect-ratio", GST_TYPE_FRACTION, 1, 1, NULL);
  }
  if (gst_structure_get_fraction (in, "framerate", &fn, &fd)
      && gst_structure_has_field (o, "framerate"))
    gst_structure_fixate_field_nearest_fraction (o, "framerate", fn, fd);
  return gst_caps_fixate (othercaps);
}

static gboolean
yt_rga_set_caps (GstBaseTransform * t, GstCaps * incaps, GstCaps * outcaps)
{
  YtRga *self = (YtRga *) t;
  if (!gst_video_info_from_caps (&self->in, incaps)
      || !gst_video_info_from_caps (&self->out, outcaps))
    return FALSE;
  GstVideoFormat f = GST_VIDEO_INFO_FORMAT (&self->in);
  self->convert = (f == GST_VIDEO_FORMAT_NV12 || f == GST_VIDEO_FORMAT_NV16)
      && (GST_VIDEO_INFO_FORMAT (&self->out) == GST_VIDEO_FORMAT_BGRx
      || GST_VIDEO_INFO_FORMAT (&self->out) == GST_VIDEO_FORMAT_BGRA);
  self->rga_in = f == GST_VIDEO_FORMAT_NV16 ? RK_FORMAT_YCbCr_422_SP : RK_FORMAT_YCbCr_420_SP;
  GstVideoColorimetry *c = &GST_VIDEO_INFO_COLORIMETRY (&self->in);
  if (c->matrix == GST_VIDEO_COLOR_MATRIX_BT601)
    self->csc = c->range == GST_VIDEO_COLOR_RANGE_0_255 ? IM_YUV_TO_RGB_BT601_FULL
        : IM_YUV_TO_RGB_BT601_LIMIT;
  else
    self->csc = IM_YUV_TO_RGB_BT709_LIMIT;
  gst_base_transform_set_passthrough (t, !self->convert);
  if (yt_log)
    g_printerr ("[yutube-rga] %s %dx%d → %s %dx%d (%s)\n",
        gst_video_format_to_string (f), self->in.width, self->in.height,
        gst_video_format_to_string (GST_VIDEO_INFO_FORMAT (&self->out)),
        self->out.width, self->out.height, self->convert ? "RGA3" : "geçiş");
  return TRUE;
}

static gboolean
yt_rga_decide_allocation (GstBaseTransform * t, GstQuery * query)
{
  YtRga *self = (YtRga *) t;
  if (!self->convert)
    return GST_BASE_TRANSFORM_CLASS (yt_rga_parent_class)->decide_allocation (t, query);
  GstCaps *caps;
  gst_query_parse_allocation (query, &caps, NULL);
  gboolean meta = gst_query_find_allocation_meta (query, GST_VIDEO_META_API_TYPE, NULL);
  if (meta != self->meta_ok) {
    self->meta_ok = meta;
    if (!meta && (self->out.width & 3))
      gst_base_transform_reconfigure_src (t);
  }
  GstVideoInfo vi;
  if (!caps || !gst_video_info_from_caps (&vi, caps))
    return FALSE;
  GstVideoAlignment al;
  gst_video_alignment_reset (&al);
  al.padding_right = GST_ROUND_UP_4 (vi.width) - vi.width;
  gst_video_info_align (&vi, &al);
  if (!self->heap)
    self->heap = g_object_new (yt_heap_allocator_get_type (), NULL);
  GstBufferPool *pool = gst_video_buffer_pool_new ();
  GstStructure *cfg = gst_buffer_pool_get_config (pool);
  gst_buffer_pool_config_set_params (cfg, caps, vi.size, 4, 0);
  gst_buffer_pool_config_set_allocator (cfg, self->heap, NULL);
  if (meta) {
    gst_buffer_pool_config_add_option (cfg, GST_BUFFER_POOL_OPTION_VIDEO_META);
    gst_buffer_pool_config_add_option (cfg, GST_BUFFER_POOL_OPTION_VIDEO_ALIGNMENT);
    gst_buffer_pool_config_set_video_alignment (cfg, &al);
  }
  if (!gst_buffer_pool_set_config (pool, cfg)) {
    gst_object_unref (pool);
    return FALSE;
  }
  while (gst_query_get_n_allocation_pools (query) > 0)
    gst_query_remove_nth_allocation_pool (query, 0);
  gst_query_add_allocation_pool (query, pool, vi.size, 4, 0);
  while (gst_query_get_n_allocation_params (query) > 0)
    gst_query_remove_nth_allocation_param (query, 0);
  gst_query_add_allocation_param (query, self->heap, NULL);
  gst_object_unref (pool);
  return GST_BASE_TRANSFORM_CLASS (yt_rga_parent_class)->decide_allocation (t, query);
}

static GstFlowReturn
yt_rga_transform (GstBaseTransform * t, GstBuffer * inbuf, GstBuffer * outbuf)
{
  YtRga *self = (YtRga *) t;
  yt_rga_read_box (self, FALSE);
  GstMemory *im = gst_buffer_peek_memory (inbuf, 0);
  GstMemory *om = gst_buffer_peek_memory (outbuf, 0);
  GstVideoMeta *mi = gst_buffer_get_video_meta (inbuf);
  GstVideoMeta *mo = gst_buffer_get_video_meta (outbuf);
  int ws = mi ? mi->stride[0] : GST_VIDEO_INFO_PLANE_STRIDE (&self->in, 0);
  int off1 = mi ? (int) mi->offset[1] : (int) GST_VIDEO_INFO_PLANE_OFFSET (&self->in, 1);
  int hs = ws > 0 ? off1 / ws : self->in.height;
  int ostride = mo ? mo->stride[0] : GST_VIDEO_INFO_PLANE_STRIDE (&self->out, 0);
  rga_buffer_t src, dst, pat;
  GstMapInfo imap = { 0 };
  gboolean mapped = FALSE;
  if (gst_buffer_n_memory (inbuf) == 1 && gst_is_dmabuf_memory (im) && im->offset == 0) {
    src = wrapbuffer_fd_t (gst_dmabuf_memory_get_fd (im), self->in.width,
        self->in.height, ws, hs, self->rga_in);
  } else {
    if (!gst_buffer_map (inbuf, &imap, GST_MAP_READ))
      return GST_FLOW_ERROR;
    mapped = TRUE;
    src = wrapbuffer_virtualaddr_t (imap.data, self->in.width, self->in.height,
        ws, hs, self->rga_in);
  }
  if (!gst_is_dmabuf_memory (om)) {
    if (mapped)
      gst_buffer_unmap (inbuf, &imap);
    GST_ELEMENT_ERROR (self, RESOURCE, FAILED, ("çıkış dmabuf değil"), (NULL));
    return GST_FLOW_ERROR;
  }
  dst = wrapbuffer_fd_t (gst_dmabuf_memory_get_fd (om), self->out.width,
      self->out.height, ostride / 4, self->out.height, RK_FORMAT_BGRA_8888);
  dst.color_space_mode = self->csc;
  memset (&pat, 0, sizeof pat);
  im_rect z = { 0 };
  imconfig (IM_CONFIG_SCHEDULER_CORE, IM_SCHEDULER_RGA3_CORE0 | IM_SCHEDULER_RGA3_CORE1);
  gint64 t0 = g_get_monotonic_time ();
  IM_STATUS r = improcess (src, dst, pat, z, z, z, IM_SYNC);
  gint64 t1 = g_get_monotonic_time ();
  if (mapped)
    gst_buffer_unmap (inbuf, &imap);
  if (r != IM_STATUS_SUCCESS) {
    GST_ELEMENT_ERROR (self, RESOURCE, FAILED, ("RGA hatası: %s", imStrError_t (r)), (NULL));
    return GST_FLOW_ERROR;
  }
  self->frames++;
  self->rga_us += t1 - t0;
  self->win_out++;
  return GST_FLOW_OK;
}

static GstFlowReturn
yt_rga_submit_input (GstBaseTransform * t, gboolean discont, GstBuffer * buf)
{
  YtRga *self = (YtRga *) t;
  gint64 now = g_get_monotonic_time ();
  self->win_in++;
  if (!self->convert)
    self->win_out++;
  if (!self->win_start)
    self->win_start = now;
  if (yt_log && now - self->win_start >= 5 * G_USEC_PER_SEC) {
    double sec = (now - self->win_start) / 1e6;
    g_printerr ("[yutube-rga] {\"event\":\"rate\",\"src_fps\":\"%d/%d\",\"in_w\":%d,\"in_h\":%d,"
        "\"out_w\":%d,\"out_h\":%d,\"mpp_out_fps\":%.1f,\"rga_out_fps\":%.1f,\"rga_ms\":%.2f,\"mode\":\"%s\"}\n",
        GST_VIDEO_INFO_FPS_N (&self->in), GST_VIDEO_INFO_FPS_D (&self->in),
        self->in.width, self->in.height, self->out.width, self->out.height,
        self->win_in / sec, self->win_out / sec,
        self->win_out ? (self->rga_us - self->win_rga) / 1000.0 / self->win_out : 0.0,
        self->convert ? "rga" : "gecis");
    self->win_in = self->win_out = 0;
    self->win_start = now;
    self->win_rga = self->rga_us;
  }
  return GST_BASE_TRANSFORM_CLASS (yt_rga_parent_class)->submit_input_buffer (t, discont, buf);
}

static void
yt_rga_finalize (GObject * o)
{
  YtRga *self = (YtRga *) o;
  g_free (self->box_path);
  if (self->heap)
    gst_object_unref (self->heap);
  G_OBJECT_CLASS (yt_rga_parent_class)->finalize (o);
}

static void
yt_rga_class_init (YtRgaClass * k)
{
  GstElementClass *ek = GST_ELEMENT_CLASS (k);
  GstBaseTransformClass *tk = GST_BASE_TRANSFORM_CLASS (k);
  G_OBJECT_CLASS (k)->finalize = yt_rga_finalize;
  gst_element_class_add_static_pad_template (ek, &yt_rga_sink_tmpl);
  gst_element_class_add_static_pad_template (ek, &yt_rga_src_tmpl);
  gst_element_class_set_static_metadata (ek, "YuTube RGA dönüştürücü",
      "Filter/Converter/Video/Scaler/Hardware",
      "NV12/NV16 → BGRx, çizim boyutuna RGA3 ile ölçekleme", "YuTube");
  tk->transform_caps = yt_rga_transform_caps;
  tk->fixate_caps = yt_rga_fixate_caps;
  tk->set_caps = yt_rga_set_caps;
  tk->decide_allocation = yt_rga_decide_allocation;
  tk->transform = yt_rga_transform;
  tk->submit_input_buffer = yt_rga_submit_input;
  tk->passthrough_on_same_caps = TRUE;
}

static void
yt_rga_init (YtRga * self)
{
  self->box_path = g_strdup (g_getenv ("YUTUBE_VIDEO_BOX"));
  self->meta_ok = TRUE;
  /* Ölçüm kontrol kolu: çözücü kayıtlı kalır, RGA dönüşümü yapılmaz (kare olduğu gibi geçer). */
  self->off = g_getenv ("YUTUBE_RGA_OFF") != NULL;
  gst_base_transform_set_qos_enabled (GST_BASE_TRANSFORM (self), TRUE);
}

/* ---------- yutubemppdec: mppvideodec ! yutubergaconvert ---------- */

typedef struct
{
  GstBin parent;
} YtDec;

typedef struct
{
  GstBinClass parent_class;
} YtDecClass;

GType yt_dec_get_type (void);
G_DEFINE_TYPE (YtDec, yt_dec, GST_TYPE_BIN);

static GstStaticPadTemplate yt_dec_sink_tmpl = GST_STATIC_PAD_TEMPLATE ("sink",
    GST_PAD_SINK, GST_PAD_ALWAYS,
    GST_STATIC_CAPS ("video/x-h264, parsed = (boolean) true, alignment = (string) au; "
        "video/x-h265, parsed = (boolean) true, alignment = (string) au; "
        "video/x-av1, parsed = (boolean) true; video/x-vp8; video/x-vp9"));
static GstStaticPadTemplate yt_dec_src_tmpl = GST_STATIC_PAD_TEMPLATE ("src",
    GST_PAD_SRC, GST_PAD_ALWAYS, GST_STATIC_CAPS ("video/x-raw"));

static void
yt_dec_class_init (YtDecClass * k)
{
  GstElementClass *ek = GST_ELEMENT_CLASS (k);
  gst_element_class_add_static_pad_template (ek, &yt_dec_sink_tmpl);
  gst_element_class_add_static_pad_template (ek, &yt_dec_src_tmpl);
  gst_element_class_set_static_metadata (ek, "YuTube MPP+RGA video çözücü",
      "Codec/Decoder/Video/Hardware",
      "Rockchip MPP çözme, RGA3 ile çizim boyutunda BGRx çıkış", "YuTube");
}

static void
yt_dec_init (YtDec * self)
{
  GstElement *dec = gst_element_factory_make ("mppvideodec", NULL);
  GstElement *conv = gst_element_factory_make ("yutubergaconvert", NULL);
  if (!dec || !conv) {
    GST_ERROR_OBJECT (self, "mppvideodec ya da yutubergaconvert yok");
    if (dec)
      gst_object_unref (dec);
    if (conv)
      gst_object_unref (conv);
    return;
  }
  gst_bin_add_many (GST_BIN (self), dec, conv, NULL);
  gst_element_link (dec, conv);
  GstPad *ds = gst_element_get_static_pad (dec, "sink");
  GstPad *cs = gst_element_get_static_pad (conv, "src");
  gst_element_add_pad (GST_ELEMENT (self), gst_ghost_pad_new_from_template ("sink", ds,
          gst_static_pad_template_get (&yt_dec_sink_tmpl)));
  gst_element_add_pad (GST_ELEMENT (self), gst_ghost_pad_new_from_template ("src", cs,
          gst_static_pad_template_get (&yt_dec_src_tmpl)));
  gst_object_unref (ds);
  gst_object_unref (cs);
}

gboolean yt_plane_register (GstPlugin * p);

static gboolean
plugin_init (GstPlugin * p)
{
  GST_DEBUG_CATEGORY_INIT (yt_debug, "yutuberga", 0, "YuTube RGA");
  yt_log = g_getenv ("YUTUBE_DEBUG") != NULL;
  if (!yt_plane_register (p))
    return FALSE;
  if (access ("/dev/rga", F_OK) != 0)
    return TRUE;
  return gst_element_register (p, "yutubergaconvert", GST_RANK_NONE, yt_rga_get_type ())
      && gst_element_register (p, "yutubemppdec", GST_RANK_PRIMARY + 2, yt_dec_get_type ());
}

#define PACKAGE "yutube"
GST_PLUGIN_DEFINE (GST_VERSION_MAJOR, GST_VERSION_MINOR, yutuberga,
    "YuTube RK3588 RGA", plugin_init, "0.9", "LGPL", "yutube", "yutube")
