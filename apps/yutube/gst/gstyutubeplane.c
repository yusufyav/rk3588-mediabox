/* YuTube RK3588: the video plane sink.
 *
 * WebKit's westeros hole-punch path (WEBKIT_GST_HOLE_PUNCH_QUIRK=westeros) makes
 * an element named "westerossink", gives it the <video> rectangle through the
 * "rectangle" property and leaves a transparent hole in the page where the
 * video is. This is that element on RK3588: it draws nothing itself. Every
 * frame mppvideodec decodes (an NV12 dma-buf) goes, with its fd, over a unix
 * socket to the YuTube window (YUTUBE_PLANE_SOCK), which puts it on a Wayland
 * subsurface under the page; weston scans it out on a VOP2 plane. The frame is
 * not copied, converted or drawn by the GPU on the way.
 *
 * Messages (SOCK_SEQPACKET):
 *   sink -> window  YtPlaneMsg, with the frame's dma-buf fd for kind 1
 *   window -> sink  guint64 id: the window no longer uses that frame
 */
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <gst/gst.h>
#include <gst/allocators/allocators.h>
#include <gst/video/video.h>
#include <gst/video/gstvideosink.h>

GST_DEBUG_CATEGORY_STATIC (ytp_debug);
#define GST_CAT_DEFAULT ytp_debug

#define YTP_MAGIC 0x31505459u   /* "YTP1" */
#define YTP_MAX_HELD 8

typedef struct
{
  guint32 magic;
  guint32 kind;                 /* 1 frame, 2 rectangle, 3 clear */
  guint64 id;
  guint32 width, height;
  guint32 fourcc;
  guint32 n_planes;
  guint32 stride[3];
  guint32 offset[3];
  guint64 modifier;
  gint32 rect[4];               /* x, y, w, h in the page's device pixels */
} YtPlaneMsg;

typedef struct
{
  GstVideoSink parent;
  GMutex lock;
  int fd;
  gint32 rect[4];
  gfloat zorder;
  gboolean immediate;
  guint res_usage;
  guint64 next_id;
  GHashTable *held;             /* id -> GstBuffer */
  GstVideoInfo info;
  guint32 fourcc;
  gboolean warned;
  /* What became of every frame (diagnostics line with YUTUBE_DEBUG, and at stop). A frame not
   * handed to the window is returned as GST_BASE_SINK_FLOW_DROPPED, so GstBaseSink counts it
   * in its "stats" and posts QoS: WebKit's droppedVideoFrames sees it. */
  guint64 n_in, n_sent, n_no_window, n_full, n_again, n_not_dmabuf;
  gint64 stats_at;
} YtPlaneSink;

typedef struct
{
  GstVideoSinkClass parent_class;
} YtPlaneSinkClass;

GType yt_plane_sink_get_type (void);
G_DEFINE_TYPE (YtPlaneSink, yt_plane_sink, GST_TYPE_VIDEO_SINK);

enum
{ PROP_0, PROP_RECTANGLE, PROP_ZORDER, PROP_IMMEDIATE, PROP_RES_USAGE };

static GstStaticPadTemplate ytp_sink_tmpl = GST_STATIC_PAD_TEMPLATE ("sink",
    GST_PAD_SINK, GST_PAD_ALWAYS,
    GST_STATIC_CAPS ("video/x-raw, format = (string) { NV12, NV16 }; "
        "video/x-raw(memory:DMABuf), format = (string) { NV12, NV16 }"));

static void
ytp_connect (YtPlaneSink * s)
{
  const char *path = g_getenv ("YUTUBE_PLANE_SOCK");
  struct sockaddr_un a = {.sun_family = AF_UNIX };
  if (s->fd >= 0 || !path || strlen (path) >= sizeof a.sun_path)
    return;
  strcpy (a.sun_path, path);
  int fd = socket (AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
  if (fd < 0)
    return;
  if (connect (fd, (struct sockaddr *) &a, sizeof a) < 0) {
    if (!s->warned)
      GST_WARNING_OBJECT (s, "connect %s: %s", path, g_strerror (errno));
    s->warned = TRUE;
    close (fd);
    return;
  }
  s->fd = fd;
  GST_INFO_OBJECT (s, "connected to %s", path);
}

static void
ytp_close (YtPlaneSink * s)
{
  if (s->fd >= 0)
    close (s->fd);
  s->fd = -1;
  g_hash_table_remove_all (s->held);
}

static gboolean ytp_log;

static void
ytp_print_stats (YtPlaneSink * s, const char *why)
{
  GST_INFO_OBJECT (s, "%s: in %" G_GUINT64_FORMAT " sent %" G_GUINT64_FORMAT
      " no-window %" G_GUINT64_FORMAT " full %" G_GUINT64_FORMAT " again %" G_GUINT64_FORMAT
      " not-dmabuf %" G_GUINT64_FORMAT, why, s->n_in, s->n_sent, s->n_no_window, s->n_full,
      s->n_again, s->n_not_dmabuf);
  if (ytp_log)
    g_printerr ("[yutube-plane] {\"event\":\"plane-sink\",\"why\":\"%s\",\"in\":%" G_GUINT64_FORMAT
        ",\"sent\":%" G_GUINT64_FORMAT ",\"no_window\":%" G_GUINT64_FORMAT ",\"full\":%"
        G_GUINT64_FORMAT ",\"again\":%" G_GUINT64_FORMAT ",\"not_dmabuf\":%" G_GUINT64_FORMAT
        ",\"held\":%u}\n", why, s->n_in, s->n_sent, s->n_no_window, s->n_full, s->n_again,
        s->n_not_dmabuf, g_hash_table_size (s->held));
}

/* Called with the lock held. */
/* Called with the lock held. */
static gboolean
ytp_send (YtPlaneSink * s, YtPlaneMsg * m, int fd)
{
  struct iovec io = {.iov_base = m,.iov_len = sizeof *m };
  union
  {
    char buf[CMSG_SPACE (sizeof (int))];
    struct cmsghdr align;
  } u;
  struct msghdr h = {.msg_iov = &io,.msg_iovlen = 1 };
  m->magic = YTP_MAGIC;
  memcpy (m->rect, s->rect, sizeof m->rect);
  if (fd >= 0) {
    memset (&u, 0, sizeof u);
    h.msg_control = u.buf;
    h.msg_controllen = sizeof u.buf;
    struct cmsghdr *c = CMSG_FIRSTHDR (&h);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN (sizeof (int));
    memcpy (CMSG_DATA (c), &fd, sizeof fd);
  }
  if (sendmsg (s->fd, &h, MSG_NOSIGNAL | MSG_DONTWAIT) < 0) {
    if (errno == EAGAIN)
      return FALSE;
    GST_WARNING_OBJECT (s, "send: %s; the window went away", g_strerror (errno));
    ytp_close (s);
    return FALSE;
  }
  return TRUE;
}

/* Called with the lock held. */
static void
ytp_drain (YtPlaneSink * s, int timeout_ms)
{
  while (s->fd >= 0) {
    guint64 id;
    if (timeout_ms > 0) {
      struct timeval tv = {.tv_sec = 0,.tv_usec = timeout_ms * 1000 };
      fd_set r;
      FD_ZERO (&r);
      FD_SET (s->fd, &r);
      if (select (s->fd + 1, &r, NULL, NULL, &tv) <= 0)
        return;
      timeout_ms = 0;
    }
    ssize_t n = recv (s->fd, &id, sizeof id, MSG_DONTWAIT);
    if (n == sizeof id) {
      g_hash_table_remove (s->held, &id);
      continue;
    }
    if (n == 0 || (n < 0 && errno != EAGAIN && errno != EINTR)) {
      ytp_close (s);
    }
    return;
  }
}

static GstFlowReturn
ytp_show_frame (GstVideoSink * vs, GstBuffer * buf)
{
  YtPlaneSink *s = (YtPlaneSink *) vs;
  /* Every way out below that does not hand the frame to the window is a drop, and says so. */
  GstFlowReturn ret = GST_BASE_SINK_FLOW_DROPPED;
  g_mutex_lock (&s->lock);
  s->n_in++;
  ytp_connect (s);
  if (s->fd < 0) {
    s->n_no_window++;
    goto out;
  }
  ytp_drain (s, 0);
  if (g_hash_table_size (s->held) >= YTP_MAX_HELD)
    ytp_drain (s, 30);
  if (s->fd < 0) {
    s->n_no_window++;
    goto out;
  }
  if (g_hash_table_size (s->held) >= YTP_MAX_HELD) {
    GST_DEBUG_OBJECT (s, "window holds %u frames; dropping one",
        g_hash_table_size (s->held));
    s->n_full++;
    goto out;
  }
  if (gst_buffer_n_memory (buf) != 1
      || !gst_is_dmabuf_memory (gst_buffer_peek_memory (buf, 0))) {
    /* Nothing reaches the plane: the video would be black without a word. */
    if (!s->n_not_dmabuf)
      GST_ELEMENT_WARNING (s, STREAM, FORMAT, (NULL),
          ("frame is not one dma-buf (%u memories); the video plane cannot show it",
              gst_buffer_n_memory (buf)));
    s->n_not_dmabuf++;
    goto out;
  }
  GstMemory *mem = gst_buffer_peek_memory (buf, 0);
  gsize moff = 0;
  gst_memory_get_sizes (mem, &moff, NULL);
  GstVideoMeta *meta = gst_buffer_get_video_meta (buf);
  YtPlaneMsg m = { 0 };
  m.kind = 1;
  m.id = ++s->next_id;
  m.width = GST_VIDEO_INFO_WIDTH (&s->info);
  m.height = GST_VIDEO_INFO_HEIGHT (&s->info);
  m.fourcc = s->fourcc;
  m.n_planes = GST_VIDEO_INFO_N_PLANES (&s->info);
  for (guint i = 0; i < m.n_planes && i < 3; i++) {
    m.stride[i] = meta ? meta->stride[i] : GST_VIDEO_INFO_PLANE_STRIDE (&s->info, i);
    m.offset[i] = moff + (meta ? meta->offset[i] : GST_VIDEO_INFO_PLANE_OFFSET (&s->info, i));
  }
  m.modifier = 0;               /* linear */
  if (ytp_send (s, &m, gst_dmabuf_memory_get_fd (mem))) {
    guint64 *k = g_new (guint64, 1);
    *k = m.id;
    g_hash_table_insert (s->held, k, gst_buffer_ref (buf));
    s->n_sent++;
    ret = GST_FLOW_OK;
  } else if (s->fd < 0) {
    s->n_no_window++;
  } else {
    s->n_again++;               /* the socket was full */
  }
out:
  if (ytp_log) {
    gint64 now = g_get_monotonic_time ();
    if (now - s->stats_at >= 5 * G_USEC_PER_SEC) {
      s->stats_at = now;
      ytp_print_stats (s, "periodic");
    }
  }
  g_mutex_unlock (&s->lock);
  return ret;
}

/* Preroll shows the frame too, but a drop there must not be returned: GstBaseSink takes any
 * return but GST_FLOW_OK from preroll as a failure and aborts the state change
 * (gst_base_sink_do_preroll). The drop is still counted above. */
static GstFlowReturn
ytp_preroll (GstBaseSink * bs, GstBuffer * buf)
{
  GstFlowReturn r = ytp_show_frame (GST_VIDEO_SINK (bs), buf);
  return r == GST_BASE_SINK_FLOW_DROPPED ? GST_FLOW_OK : r;
}

static gboolean
ytp_set_caps (GstBaseSink * bs, GstCaps * caps)
{
  YtPlaneSink *s = (YtPlaneSink *) bs;
  GstVideoInfo vi;
  if (!gst_video_info_from_caps (&vi, caps))
    return FALSE;
  guint32 fourcc;
  switch (GST_VIDEO_INFO_FORMAT (&vi)) {
    case GST_VIDEO_FORMAT_NV12:
      fourcc = GST_MAKE_FOURCC ('N', 'V', '1', '2');
      break;
    case GST_VIDEO_FORMAT_NV16:
      fourcc = GST_MAKE_FOURCC ('N', 'V', '1', '6');
      break;
    default:
      return FALSE;
  }
  g_mutex_lock (&s->lock);
  s->info = vi;
  s->fourcc = fourcc;
  g_mutex_unlock (&s->lock);
  GST_INFO_OBJECT (s, "caps %" GST_PTR_FORMAT, caps);
  return TRUE;
}

static gboolean
ytp_stop (GstBaseSink * bs)
{
  YtPlaneSink *s = (YtPlaneSink *) bs;
  g_mutex_lock (&s->lock);
  ytp_print_stats (s, "stop");
  if (s->fd >= 0) {
    YtPlaneMsg m = { 0 };
    m.kind = 3;
    ytp_send (s, &m, -1);
  }
  ytp_close (s);
  g_mutex_unlock (&s->lock);
  return TRUE;
}

static gboolean
ytp_propose_allocation (GstBaseSink * bs, GstQuery * q)
{
  gst_query_add_allocation_meta (q, GST_VIDEO_META_API_TYPE, NULL);
  return TRUE;
}

static void
ytp_set_property (GObject * o, guint id, const GValue * v, GParamSpec * p)
{
  YtPlaneSink *s = (YtPlaneSink *) o;
  g_mutex_lock (&s->lock);
  switch (id) {
    case PROP_RECTANGLE:{
      const char *r = g_value_get_string (v);
      gint32 x, y, w, h;
      if (r && sscanf (r, "%d,%d,%d,%d", &x, &y, &w, &h) == 4) {
        gboolean changed = s->rect[0] != x || s->rect[1] != y
            || s->rect[2] != w || s->rect[3] != h;
        s->rect[0] = x;
        s->rect[1] = y;
        s->rect[2] = w;
        s->rect[3] = h;
        if (changed) {
          GST_DEBUG_OBJECT (s, "rectangle %s", r);
          ytp_connect (s);
          if (s->fd >= 0) {
            YtPlaneMsg m = { 0 };
            m.kind = 2;
            ytp_send (s, &m, -1);
          }
        }
      }
      break;
    }
    case PROP_ZORDER:
      s->zorder = g_value_get_float (v);
      break;
    case PROP_IMMEDIATE:
      s->immediate = g_value_get_boolean (v);
      break;
    case PROP_RES_USAGE:
      s->res_usage = g_value_get_uint (v);
      break;
    default:
      G_OBJECT_WARN_INVALID_PROPERTY_ID (o, id, p);
  }
  g_mutex_unlock (&s->lock);
}

static void
ytp_get_property (GObject * o, guint id, GValue * v, GParamSpec * p)
{
  YtPlaneSink *s = (YtPlaneSink *) o;
  g_mutex_lock (&s->lock);
  switch (id) {
    case PROP_RECTANGLE:{
      char *r = g_strdup_printf ("%d,%d,%d,%d", s->rect[0], s->rect[1],
          s->rect[2], s->rect[3]);
      g_value_take_string (v, r);
      break;
    }
    case PROP_ZORDER:
      g_value_set_float (v, s->zorder);
      break;
    case PROP_IMMEDIATE:
      g_value_set_boolean (v, s->immediate);
      break;
    case PROP_RES_USAGE:
      g_value_set_uint (v, s->res_usage);
      break;
    default:
      G_OBJECT_WARN_INVALID_PROPERTY_ID (o, id, p);
  }
  g_mutex_unlock (&s->lock);
}

static void
ytp_finalize (GObject * o)
{
  YtPlaneSink *s = (YtPlaneSink *) o;
  ytp_close (s);
  g_hash_table_destroy (s->held);
  g_mutex_clear (&s->lock);
  G_OBJECT_CLASS (yt_plane_sink_parent_class)->finalize (o);
}

static void
yt_plane_sink_init (YtPlaneSink * s)
{
  g_mutex_init (&s->lock);
  s->fd = -1;
  s->held = g_hash_table_new_full (g_int64_hash, g_int64_equal, g_free,
      (GDestroyNotify) gst_buffer_unref);
  gst_video_info_init (&s->info);
}

static void
yt_plane_sink_class_init (YtPlaneSinkClass * k)
{
  GObjectClass *ok = (GObjectClass *) k;
  GstElementClass *ek = (GstElementClass *) k;
  GstBaseSinkClass *bk = (GstBaseSinkClass *) k;
  ok->set_property = ytp_set_property;
  ok->get_property = ytp_get_property;
  ok->finalize = ytp_finalize;
  g_object_class_install_property (ok, PROP_RECTANGLE,
      g_param_spec_string ("rectangle", "Rectangle", "x,y,w,h of the video",
          NULL, G_PARAM_READWRITE | G_PARAM_STATIC_STRINGS));
  g_object_class_install_property (ok, PROP_ZORDER,
      g_param_spec_float ("zorder", "Z order", "Accepted, unused", 0, 1, 0,
          G_PARAM_READWRITE | G_PARAM_STATIC_STRINGS));
  g_object_class_install_property (ok, PROP_IMMEDIATE,
      g_param_spec_boolean ("immediate-output", "Immediate output",
          "Accepted, unused", FALSE, G_PARAM_READWRITE | G_PARAM_STATIC_STRINGS));
  g_object_class_install_property (ok, PROP_RES_USAGE,
      g_param_spec_uint ("res-usage", "Resource usage", "Accepted, unused", 0,
          G_MAXUINT, 0, G_PARAM_READWRITE | G_PARAM_STATIC_STRINGS));
  gst_element_class_add_static_pad_template (ek, &ytp_sink_tmpl);
  gst_element_class_set_static_metadata (ek, "YuTube video plane sink",
      "Sink/Video", "Hands MPP dma-buf frames to the YuTube window's plane",
      "MediaBox");
  bk->set_caps = ytp_set_caps;
  bk->stop = ytp_stop;
  bk->propose_allocation = ytp_propose_allocation;
  bk->preroll = ytp_preroll;
  ((GstVideoSinkClass *) k)->show_frame = ytp_show_frame;
}

gboolean
yt_plane_register (GstPlugin * p)
{
  GST_DEBUG_CATEGORY_INIT (ytp_debug, "yutubeplane", 0, "YuTube plane sink");
  ytp_log = g_getenv ("YUTUBE_DEBUG") != NULL;
  return gst_element_register (p, "westerossink", GST_RANK_NONE,
      yt_plane_sink_get_type ());
}
