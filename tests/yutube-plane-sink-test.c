/* YuTube's video plane sink (apps/yutube/gst/gstyutubeplane.c), on the workstation.
 *
 * A frame the sink does not hand to the window must be counted as dropped by
 * GstBaseSink (its "stats", which WebKit's droppedVideoFrames reads), never
 * returned as rendered. Three cases, each with N frames through appsrc:
 *
 *   no-window    YUTUBE_PLANE_SOCK names no listener: all N dropped
 *   full         a window that takes frames and never gives one back: the
 *                sink holds YTP_MAX_HELD (8) and drops the rest
 *   not-dmabuf   system-memory frames with a window: all dropped, one warning
 *
 * The dma-buf frames are memfds wrapped by GstDmabufAllocator: the sink checks
 * the allocator and passes the descriptor on, which is all this needs.
 * Built and run by tests/check-yutube-plane-sink.sh.
 */
#define _GNU_SOURCE
#include <gst/gst.h>
#include <gst/allocators/allocators.h>
#include <gst/app/gstappsrc.h>
#include <gst/video/video.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

gboolean yt_plane_register (GstPlugin * p);

static gboolean
plugin_init (GstPlugin * p)
{
  return yt_plane_register (p);
}

#define N 20
#define W 64
#define H 64

static int failures;

static void
check (const char *what, guint64 got, guint64 want)
{
  printf ("%s %s: %" G_GUINT64_FORMAT " (expected %" G_GUINT64_FORMAT ")\n",
      got == want ? "ok  " : "FAIL", what, got, want);
  if (got != want)
    failures++;
}

/* Runs N frames; returns the sink's dropped and rendered counts and the warnings posted. */
static void
run (gboolean dmabuf, guint64 * dropped, guint64 * rendered, int *warnings)
{
  GstElement *pipe = gst_pipeline_new (NULL);
  GstElement *src = gst_element_factory_make ("appsrc", NULL);
  GstElement *sink = gst_element_factory_make ("westerossink", NULL);
  GstCaps *caps = gst_caps_new_simple ("video/x-raw", "format", G_TYPE_STRING, "NV12",
      "width", G_TYPE_INT, W, "height", G_TYPE_INT, H, "framerate", GST_TYPE_FRACTION, 30, 1,
      NULL);
  g_object_set (src, "caps", caps, "format", GST_FORMAT_TIME, NULL);
  g_object_set (sink, "sync", FALSE, "qos", TRUE, NULL);
  gst_caps_unref (caps);
  gst_bin_add_many (GST_BIN (pipe), src, sink, NULL);
  gst_element_link (src, sink);
  gst_element_set_state (pipe, GST_STATE_PLAYING);
  GstAllocator *dma = gst_dmabuf_allocator_new ();
  gsize size = W * H * 3 / 2;
  for (int i = 0; i < N; i++) {
    GstBuffer *b;
    if (dmabuf) {
      int fd = memfd_create ("frame", MFD_CLOEXEC);
      if (ftruncate (fd, size) < 0)
        return;
      b = gst_buffer_new ();
      gst_buffer_append_memory (b, gst_dmabuf_allocator_alloc (dma, fd, size));
    } else {
      b = gst_buffer_new_allocate (NULL, size, NULL);
    }
    GST_BUFFER_PTS (b) = i * GST_SECOND / 30;
    GST_BUFFER_DURATION (b) = GST_SECOND / 30;
    gst_app_src_push_buffer (GST_APP_SRC (src), b);
  }
  gst_app_src_end_of_stream (GST_APP_SRC (src));
  GstBus *bus = gst_element_get_bus (pipe);
  *warnings = 0;
  for (;;) {
    GstMessage *m = gst_bus_timed_pop (bus, 10 * GST_SECOND);
    if (!m)
      break;
    GstMessageType t = GST_MESSAGE_TYPE (m);
    if (t == GST_MESSAGE_WARNING)
      (*warnings)++;
    gst_message_unref (m);
    if (t == GST_MESSAGE_EOS || t == GST_MESSAGE_ERROR)
      break;
  }
  GstStructure *st = NULL;
  g_object_get (sink, "stats", &st, NULL);
  gst_structure_get_uint64 (st, "dropped", dropped);
  gst_structure_get_uint64 (st, "rendered", rendered);
  gst_structure_free (st);
  gst_element_set_state (pipe, GST_STATE_NULL);
  gst_object_unref (bus);
  gst_object_unref (pipe);
  gst_object_unref (dma);
}

/* A window that accepts the sink and reads its messages, giving nothing back. */
static int listener = -1, peer = -1;

static gpointer
window_thread (gpointer data)
{
  (void) data;
  peer = accept (listener, NULL, NULL);
  char buf[256], cbuf[64];
  for (;;) {
    struct iovec io = {.iov_base = buf,.iov_len = sizeof buf };
    struct msghdr h = {.msg_iov = &io,.msg_iovlen = 1,.msg_control = cbuf,
      .msg_controllen = sizeof cbuf
    };
    ssize_t n = recvmsg (peer, &h, MSG_CMSG_CLOEXEC);
    if (n <= 0)
      return NULL;
    for (struct cmsghdr * c = CMSG_FIRSTHDR (&h); c; c = CMSG_NXTHDR (&h, c))
      if (c->cmsg_type == SCM_RIGHTS) {
        int fd;
        memcpy (&fd, CMSG_DATA (c), sizeof fd);
        close (fd);
      }
  }
}

int
main (int argc, char **argv)
{
  gst_init (&argc, &argv);
  gst_plugin_register_static (GST_VERSION_MAJOR, GST_VERSION_MINOR, "yutubeplane-test",
      "test", plugin_init, "1.0", "LGPL", "test", "test", "test");
  guint64 dropped = 0, rendered = 0;
  int warnings = 0;
  char path[108];

  g_snprintf (path, sizeof path, "%s/yutube-plane-test-%d.sock", g_get_tmp_dir (), getpid ());
  g_setenv ("YUTUBE_PLANE_SOCK", path, TRUE);

  run (TRUE, &dropped, &rendered, &warnings);
  check ("no-window: dropped", dropped, N);
  check ("no-window: rendered", rendered, 0);

  listener = socket (AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0);
  struct sockaddr_un a = {.sun_family = AF_UNIX };
  strcpy (a.sun_path, path);
  unlink (path);
  if (bind (listener, (struct sockaddr *) &a, sizeof a) < 0 || listen (listener, 1) < 0) {
    perror ("listen");
    return 2;
  }
  GThread *t = g_thread_new ("window", window_thread, NULL);
  run (TRUE, &dropped, &rendered, &warnings);
  /* The prerolled first frame is sent at preroll and rendered again in PLAYING, so the 8 held
   * are frames 0, 0, 1 .. 6: 7 rendered, 13 dropped. */
  check ("full: rendered", rendered, 7);
  check ("full: dropped", dropped, N - 7);
  shutdown (peer, SHUT_RDWR);
  g_thread_join (t);
  close (peer);

  t = g_thread_new ("window", window_thread, NULL);
  run (FALSE, &dropped, &rendered, &warnings);
  check ("not-dmabuf: dropped", dropped, N);
  check ("not-dmabuf: rendered", rendered, 0);
  check ("not-dmabuf: warnings posted", warnings, 1);
  shutdown (peer, SHUT_RDWR);
  g_thread_join (t);
  close (listener);
  unlink (path);
  return failures ? 1 : 0;
}
