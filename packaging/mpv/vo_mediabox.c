/*
 * vo_mediabox: draw on MediaBox's own video plane.
 *
 * This appliance's interface is not a compositor and never will be. It is one
 * process that holds DRM master on the Rockchip display controller and scans
 * its own Slint surface out on Cluster0, the primary window of video port 0.
 * The same video port drives a second window, Esmart0, which takes NV12 and
 * NV15 and has a scaler of its own:
 *
 *     Video Port0  PLANE_MASK  Cluster0 | Esmart0
 *     plane 57  Cluster0      Primary  zpos 0
 *     plane 73  Esmart0-win0           zpos 11  FEATURE scale=0x1
 *               NV12 NV21 NV16 NV61 NV24 NV42 NV15 NV20 NV30 ...
 *
 * So a film does not need a compositor and does not need the display: it needs
 * somebody who already holds master to put the decoder's own buffer on that
 * second window. This output does exactly that and nothing else. It decodes
 * through MPP as before, and instead of drawing anywhere it hands the frame's
 * dma-buf file descriptors to the interface over a unix socket, with SCM_RIGHTS.
 * The interface imports them on the card it has open, gives them a framebuffer
 * and calls SetPlane. Nothing is copied, nothing is converted on the CPU, and
 * the television never changes hands.
 *
 * The buffer goes back when it is safe to draw into again. SetPlane takes
 * effect at the next vertical blank, so the interface releases a frame only
 * once a later one has replaced it on the wire; until that release arrives this
 * output keeps its own reference to the image, which is what stops MPP handing
 * the same buffer back to the decoder while the panel is still reading it.
 *
 * The wire is one fixed-size message per frame so that a frame and its
 * descriptors can never be split across a read. It is written down in two
 * places: here, and in the interface's video.rs, whose test asserts the size.
 *
 *      0  magic 'MBV1'   16  fourcc      32  pitches[4]   64  modifier
 *      4  kind            20  width       48  offsets[4]   72  descriptors
 *      8  id              24  height                       76  flags
 *                         28  planes                       80  display width
 *                                                          84  display height
 *
 * A picture subtitle travels on the same wire as its own kind; see
 * send_subtitle.
 *
 * This file is part of mpv, and is licensed under the same terms.
 */

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include <drm_fourcc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

#include "common/common.h"
#include "common/msg.h"
#include "osdep/io.h"
#include "osdep/poll_wrapper.h"
#include "osdep/timer.h"
#include "input/input.h"
#include "input/keycodes.h"
#include "sub/draw_bmp.h"
#include "sub/osd.h"
#include "video/fmt-conversion.h"
#include "video/hwdec.h"
#include "video/img_format.h"
#include "video/mp_image.h"
#include "vo.h"

#define MBV_MAGIC     0x3156424dU  /* "MBV1" on a little-endian machine. */
#define MBV_FRAME     0U
#define MBV_STOP      1U
#define MBV_RELEASE   2U
#define MBV_HDR       3U
#define MBV_SUBTITLE  4U
#define MBV_MESSAGE   88
#define MBV_REPLY     16
#define MBV_MAX_FDS   4

/* How many frames may be with the interface at once.
 *
 * The interface holds at most three: the two it has committed (the one on the
 * panel and the one before it, which is released when a third is committed)
 * and one waiting for the next vertical blank. One more covers a release still
 * on the wire. A frame is only ever let go when the interface says the panel
 * is finished with it: what it has not released may be the one being scanned
 * out, and handing that back to MPP lets the decoder draw into the picture on
 * the television. When all of these are out, the new frame is not sent (see
 * draw_frame) -- that buffer was never on the panel, so it is the one that can
 * safely go back. Kept small because each is one of MPP's fixed pool. */
#define MBV_IN_FLIGHT 4

/* How long a full output waits for the interface to give a frame back before
 * it drops the new one instead: two fields at 50 Hz. */
#define MBV_FULL_WAIT_MS 40

/* How long uninit waits for the interface to take the plane off and give
 * every frame back before the buffers go back to MPP regardless. */
#define MBV_STOP_WAIT_MS 500

#define MBV_SOCKET "/run/mediabox-ui/video.sock"

/* The widest a picture subtitle is drawn here. A Blu-ray's PGS is authored on
 * a 1920x1080 canvas, a UHD disc's too, so a 4K film's subtitle drawn at 4K
 * would be the same pixels four times over; the interface scales it to the
 * picture as Kodi does. */
#define MBV_SUB_MAX_W 1920

struct held {
    uint64_t id;
    struct mp_image *image;
    /* A VA-API frame's dma-buf mapping (map_vaapi); NULL for the others. */
    AVFrame *mapped;
};

struct priv {
    int fd;
    uint64_t next_id;
    struct held held[MBV_IN_FLIGHT];
    int nheld;
    int d_w, d_h;
    uint32_t colour;
    bool said_full;
    uint64_t dropped_full;
    /* wakeup()'s pipe: wait_events sleeps on it and on the socket. */
    int wakeup_pipe[2];
    /* The interface has gone and the film has already been told to stop. */
    bool lost;
    /* This output is being torn down; a failed write is expected, not news. */
    bool closing;

    /* --video-sync=display-*, "Oynatımı görüntüye eşitle": see display_sync. */
    int drm;
    int crtc_index;
    uint32_t crtc_id;
    double display_fps;
    int64_t display_checked;
    bool said_vblank;

    /* MEDIABOX_VO_TRACE: see trace_frame. */
    FILE *trace;

    /* Picture subtitles: see send_subtitle. */
    struct mp_draw_sub_cache *sub_cache;
    int sub_w, sub_h;
    bool sub_shown;

    /* The MPP device a software-decoded frame is uploaded into: see
     * offer_upload. */
    AVBufferRef *upload_device;
    struct mp_hwdec_ctx upload;
    int upload_formats[6];
    /* That device is VA-API's: its frames are taken too. */
    bool vaapi;
};

/* Which matrix, which range and which transfer curve the frame carries.
 *
 * The display controller does the YCbCr to RGB conversion in hardware and
 * defaults to BT.601 limited, which is right for a DVD and wrong for everything
 * this appliance is for. Packed into one word: the encoding in the low four
 * bits in the plane's own enum order, the range in the next four, and the
 * transfer curve in the four above that, in the vendor driver's own EOTF
 * numbering so the interface passes it straight through.
 *
 * The transfer curve is the one that was missing, and its absence was not a
 * dull picture: the plane's EOTF is a property of the *plane*, not of the
 * frame, so it survives whoever set it last. Kodi leaves it on ST 2084 after
 * an HDR film, this player never wrote it, and the next SDR film was scanned
 * out as if it were PQ -- measured, `format: NV12  color: HDR10[2]`, and on
 * the television a magenta picture. */
static uint32_t colour_flags(const struct mp_image_params *params)
{
    uint32_t encoding;
    switch (params->repr.sys) {
    case PL_COLOR_SYSTEM_BT_709:
        encoding = 1;
        break;
    case PL_COLOR_SYSTEM_BT_2020_NC:
    case PL_COLOR_SYSTEM_BT_2020_C:
        encoding = 2;
        break;
    default:
        encoding = 0;
        break;
    }
    uint32_t full = params->repr.levels == PL_COLOR_LEVELS_FULL ? 1 : 0;

    /* The vendor driver's EOTF enum: 0 traditional gamma (SDR), 2 SMPTE
     * ST 2084, 3 BT.2100 HLG. Anything else is SDR as far as this plane is
     * concerned. */
    uint32_t eotf;
    switch (params->color.transfer) {
    case PL_COLOR_TRC_PQ:
        eotf = 2;
        break;
    case PL_COLOR_TRC_HLG:
        eotf = 3;
        break;
    default:
        eotf = 0;
        break;
    }
    return encoding | (full << 4) | (eotf << 8);
}

/* CTA-861 chromaticity: 0.00002 per step. */
static uint16_t cie(float v)
{
    if (!(v > 0.0f))
        return 0;
    float steps = v * 50000.0f + 0.5f;
    return steps > 65535.0f ? 65535 : (uint16_t)steps;
}

static uint16_t clamp16(float v)
{
    if (!(v > 0.0f))
        return 0;
    return v > 65535.0f ? 65535 : (uint16_t)(v + 0.5f);
}

static void put16(uint8_t *at, uint16_t value)
{
    memcpy(at, &value, sizeof(value));
}

static void put32(uint8_t *at, uint32_t value)
{
    memcpy(at, &value, sizeof(value));
}

static void put64(uint8_t *at, uint64_t value)
{
    memcpy(at, &value, sizeof(value));
}

/* Which decoded picture each frame id is, for the interface's own trace
 * (MEDIABOX_TV_FRAME_TRACE) to be joined to: one line per event,
 * `<CLOCK_MONOTONIC microseconds> <event> <id> <pts>`, the clock the
 * interface and the kernel's vblank timestamps use.
 *
 *   S id pts    sent to the interface
 *   R id 0      the interface gave it back
 *   D 0 pts     not sent: every buffer was out (draw_frame) */
static void trace_frame(struct priv *p, char event, uint64_t id, double pts)
{
    if (!p->trace)
        return;
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    fprintf(p->trace, "%lld %c %llu %.6f\n",
            (long long)now.tv_sec * 1000000 + now.tv_nsec / 1000, event,
            (unsigned long long)id, pts);
}

/* Let go of one frame, whatever the reason. */
static void release_held(struct priv *p, int index)
{
    talloc_free(p->held[index].image);
    av_frame_free(&p->held[index].mapped);
    for (int i = index; i + 1 < p->nheld; i++)
        p->held[i] = p->held[i + 1];
    p->nheld--;
}

/* The interface is gone, so the picture is gone with it.
 *
 * On this appliance the panel belongs to the interface: this output owns no
 * display, it hands frames to a process that does. When that process dies --
 * a crash, a restart, a deploy -- there is nowhere for a frame to go ever
 * again, because a new interface is a new surface and this connection cannot
 * be remade.
 *
 * What mpv does by itself in that situation is keep going. A video output that
 * refuses frames does not stop the demuxer, the decoder or the sound, so the
 * film plays on into nothing. Measured on the Ultra on 2026-09-20: the
 * interface went down while a film was on, came back eighteen minutes later,
 * and drew the home screen over a player that was still talking -- home screen
 * on the television, film on the speakers, for as long as the film lasted.
 *
 * So the loss of the socket ends the film. MP_KEY_CLOSE_WIN is what every
 * other output sends when its window is closed, and it is the right thing here
 * for the same reason: the window this player had was the interface.
 */
static void interface_gone(struct vo *vo, const char *why)
{
    struct priv *p = vo->priv;
    if (p->lost)
        return;
    p->lost = true;
    if (p->closing)
        return;
    MP_WARN(vo, "MediaBox arayüzü gitti (%s); film kapatılıyor\n", why);
    mp_input_put_key(vo->input_ctx, MP_KEY_CLOSE_WIN);
}

/* Everything the interface has finished with, without waiting for it. */
static void drain_releases(struct vo *vo)
{
    struct priv *p = vo->priv;
    for (;;) {
        uint8_t reply[MBV_REPLY];
        ssize_t read = recv(p->fd, reply, sizeof(reply), MSG_DONTWAIT);
        if (read < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)
                return;
            interface_gone(vo, strerror(errno));
            return;
        }
        if (read == 0) {
            interface_gone(vo, "bağlantı kapandı");
            return;
        }
        if (read != MBV_REPLY)
            continue;
        uint32_t magic, kind;
        uint64_t id;
        memcpy(&magic, reply + 0, sizeof(magic));
        memcpy(&kind, reply + 4, sizeof(kind));
        memcpy(&id, reply + 8, sizeof(id));
        if (magic != MBV_MAGIC || kind != MBV_RELEASE)
            continue;
        for (int i = 0; i < p->nheld; i++) {
            if (p->held[i].id == id) {
                trace_frame(p, 'R', id, 0);
                release_held(p, i);
                break;
            }
        }
    }
}

/* Wait up to `ms` for the socket to have something to read, then read it. */
static void wait_releases(struct vo *vo, int ms)
{
    struct priv *p = vo->priv;
    if (p->fd < 0 || p->lost)
        return;
    struct pollfd fd = { .fd = p->fd, .events = POLLIN };
    if (mp_poll(&fd, 1, MP_TIME_MS_TO_NS(ms)) > 0)
        drain_releases(vo);
}

static bool send_message(struct vo *vo, const uint8_t *message,
                         const int *fds, int nfds)
{
    struct priv *p = vo->priv;

    struct iovec iov = {
        .iov_base = (void *)message,
        .iov_len = MBV_MESSAGE,
    };
    union {
        struct cmsghdr align;
        char bytes[CMSG_SPACE(MBV_MAX_FDS * sizeof(int))];
    } control;
    memset(&control, 0, sizeof(control));

    struct msghdr header = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
    };
    if (nfds > 0) {
        header.msg_control = control.bytes;
        header.msg_controllen = CMSG_SPACE(nfds * sizeof(int));
        struct cmsghdr *cmsg = CMSG_FIRSTHDR(&header);
        cmsg->cmsg_level = SOL_SOCKET;
        cmsg->cmsg_type = SCM_RIGHTS;
        cmsg->cmsg_len = CMSG_LEN(nfds * sizeof(int));
        memcpy(CMSG_DATA(cmsg), fds, nfds * sizeof(int));
    }

    while (sendmsg(p->fd, &header, MSG_NOSIGNAL) < 0) {
        if (errno == EINTR)
            continue;
        interface_gone(vo, strerror(errno));
        return false;
    }
    return true;
}

/* "Oynatımı görüntüye eşitle", Kodi's videoplayer.usedisplayasclock: video and
 * sound timed to the display rather than the display left to catch up with
 * them. mpv's --video-sync=display-resample does it, and its manual names the
 * two things it needs from an output (DOCS/man/options.rst, --video-sync):
 *
 *   "using the detected display vertical refresh rate as a hint", and
 *   "These modes also require a vsync blocked presentation mode."
 *
 * This output had neither. It never said what the display runs at, so mpv
 * reported display-fps unavailable and fell back to `audio`; and flip_page
 * returned at once, because the interface, not this process, puts the frame
 * on the panel at its next vertical blank.
 *
 * Both come from the display controller itself, read without touching it:
 * the CRTC the interface drives has the mode it runs (the refresh is the
 * pixel clock over the whole raster, 23.976 rather than vrefresh's 24), and
 * DRM_IOCTL_WAIT_VBLANK, which any process with the card open may call, is
 * the blocking flip mpv asks for. Nothing here sets a mode or a plane.
 *
 * All of it only with a display-* mode chosen. In the default `audio` mode
 * this output does exactly what it did before: no card opened, no refresh
 * reported, no wait. */
static bool display_sync(struct vo *vo)
{
    return VS_IS_DISP(vo->opts->video_sync);
}

static double mode_fps(const drmModeModeInfo *mode)
{
    if (!mode->clock || !mode->htotal || !mode->vtotal)
        return 0;
    double fps = mode->clock * 1000.0 / ((double)mode->htotal * mode->vtotal);
    if (mode->flags & DRM_MODE_FLAG_INTERLACE)
        fps *= 2;
    if (mode->flags & DRM_MODE_FLAG_DBLSCAN)
        fps /= 2;
    if (mode->vscan > 1)
        fps /= mode->vscan;
    return fps;
}

/* The CRTC scanning out, and what it runs at. One television on this box,
 * so one active CRTC; with more than one the first is taken and named. */
static void read_display(struct vo *vo)
{
    struct priv *p = vo->priv;
    drmModeRes *res = drmModeGetResources(p->drm);
    if (!res)
        return;
    double fps = 0;
    for (int i = 0; i < res->count_crtcs; i++) {
        drmModeCrtc *crtc = drmModeGetCrtc(p->drm, res->crtcs[i]);
        if (!crtc)
            continue;
        bool active = crtc->mode_valid && crtc->buffer_id;
        if (active && fps == 0) {
            fps = mode_fps(&crtc->mode);
            if (p->crtc_id != crtc->crtc_id) {
                p->crtc_id = crtc->crtc_id;
                p->crtc_index = i;
                MP_VERBOSE(vo, "ekran: CRTC %u (%d), %dx%d\n", crtc->crtc_id, i,
                           crtc->mode.hdisplay, crtc->mode.vdisplay);
            }
        }
        drmModeFreeCrtc(crtc);
    }
    drmModeFreeResources(res);
    p->display_checked = mp_time_ns();
    if (fps > 0 && fabs(fps - p->display_fps) > 1e-6) {
        MP_INFO(vo, "ekran yenileme hızı %.6f Hz\n", fps);
        p->display_fps = fps;
        /* mpv asks again on this event (vo.c, update_display_fps). */
        vo_event(vo, VO_EVENT_WIN_STATE);
    }
}

static void open_display(struct vo *vo)
{
    struct priv *p = vo->priv;
    p->drm = -1;
    if (!display_sync(vo))
        return;
    const char *card = getenv("MEDIABOX_VIDEO_CARD");
    if (!card || !card[0])
        card = "/dev/dri/card0";
    p->drm = open(card, O_RDWR | O_CLOEXEC);
    if (p->drm < 0) {
        MP_WARN(vo, "%s açılamadı (%s); görüntüye eşitleme yapılamaz\n",
                card, strerror(errno));
        return;
    }
    read_display(vo);
}

/* The vsync blocked flip: back at the display's next vertical blank. */
static void wait_vblank(struct vo *vo)
{
    struct priv *p = vo->priv;
    if (p->drm < 0 || !p->crtc_id)
        return;
    uint32_t which = 0;
    if (p->crtc_index == 1)
        which = DRM_VBLANK_SECONDARY;
    else if (p->crtc_index > 1)
        which = (p->crtc_index << DRM_VBLANK_HIGH_CRTC_SHIFT) & DRM_VBLANK_HIGH_CRTC_MASK;
    drmVBlank vbl = { .request = { .type = DRM_VBLANK_RELATIVE | which, .sequence = 1 } };
    if (drmWaitVBlank(p->drm, &vbl) != 0 && !p->said_vblank) {
        MP_WARN(vo, "vblank beklenemedi: %s\n", strerror(errno));
        p->said_vblank = true;
    }
    /* A refresh changed for the film ("Kare hızına göre yenileme") is a new
     * rate to time to; looked at once a second, not on every frame. */
    if (mp_time_ns() - p->display_checked > MP_TIME_S_TO_NS(1))
        read_display(vo);
}

/* The VA-API device, on a machine whose decoder that is (Intel).
 *
 * Unlike MPP's, this decoder is a hwaccel and is driven through the output's
 * own device, so the device offered here is both the decoder's and the one a
 * software-decoded frame is uploaded into. Its frames are VA surfaces;
 * draw_frame exports each as dma-bufs (map_vaapi). NV12 and P010 are what the
 * display's planes scan out of what it makes. */
static void offer_vaapi(struct vo *vo)
{
    struct priv *p = vo->priv;

    if (av_hwdevice_ctx_create(&p->upload_device, AV_HWDEVICE_TYPE_VAAPI,
                               NULL, NULL, 0) < 0)
    {
        MP_WARN(vo, "VA-API aygıtı açılamadı; görüntü gösterilemez\n");
        p->upload_device = NULL;
        return;
    }
    p->vaapi = true;
    p->upload_formats[0] = IMGFMT_NV12;
    p->upload_formats[1] = IMGFMT_P010;
    p->upload_formats[2] = 0;
    p->upload = (struct mp_hwdec_ctx){
        .driver_name = "vaapi",
        .av_device_ref = p->upload_device,
        .supported_formats = p->upload_formats,
        .hw_imgfmt = IMGFMT_VAAPI,
    };
    hwdec_devices_add(vo->hwdec_devs, &p->upload);
}

/* Where a frame no hardware decoder made goes: into an MPP buffer.
 *
 * RK3588 has decoders for H.264, HEVC, VP9, AV1, AVS2 (RKVDEC) and for MPEG-1,
 * MPEG-2, MPEG-4 Part 2, H.263, VP8 and MJPEG (VPU) -- Rockchip MPP's own table,
 * osal/mpp_soc.c, "rk3588". Everything else -- VC-1, WMV, DivX 3, Theora,
 * ProRes -- is decoded in software, and its frame has no dma-buf. Refusing it
 * was "Could not initialize video chain": sound and no picture, measured on
 * the Plus on 2026-12-20.
 *
 * mpv already knows how to move such a frame onto a hardware surface: its
 * format converter puts an uploader in front of an output that takes only
 * hardware frames, if the output names a device to upload into
 * (filters/f_autoconvert.c, filters/f_hwtransfer.c, through
 * vo->hwdec_devs). FFmpeg's RKMPP device allocates DRM PRIME frames from an
 * MPP buffer group and uploads with one copy (libavutil/hwcontext_rkmpp.c,
 * rkmpp_transfer_data_to). What comes out is the same kind of frame the
 * decoder makes, so it reaches the plane the same way: one copy, no
 * conversion on the display side.
 *
 * Only what the plane scans out and the software scaler can write is
 * offered: NV12, NV16 and NV24. Esmart also takes the packed ten-bit NV15
 * and NV20, but libswscale reads them and does not write them
 * (libswscale/format.c, format_entries: { 1, 0 }), so a ten-bit frame offered
 * them found no conversion at all -- "can't find video conversion for
 * yuv422p10", no picture, measured on the Plus 2026-12-20 with ProRes 4:2:2.
 * A frame of more than eight bits that the hardware did not decode is shown
 * at eight; what the hardware decodes keeps its ten bits (NV15 from MPP).
 * Measured on the Plus, 240 frames uploaded from NV12: 0.04 ms a frame at
 * 1080p and 3.9 ms at 2160p of CPU time.
 *
 * The MPP decoders do not share it: mpv opens them by their frames method,
 * which takes no device from the output, and each makes an MPP device of its
 * own. The upload needs no more than this one.
 *
 * An FFmpeg without the MPP device is not this chip's: see offer_vaapi. */
static void offer_upload(struct vo *vo)
{
    struct priv *p = vo->priv;

    vo->hwdec_devs = hwdec_devices_create();
    enum AVHWDeviceType rkmpp = av_hwdevice_find_type_by_name("rkmpp");
    if (rkmpp == AV_HWDEVICE_TYPE_NONE) {
        offer_vaapi(vo);
        return;
    }
    if (av_hwdevice_ctx_create(&p->upload_device, rkmpp, NULL, NULL, 0) < 0)
    {
        MP_WARN(vo, "MPP aygıtı açılamadı; yazılımla çözülen görüntü gösterilemez\n");
        p->upload_device = NULL;
        return;
    }
    const enum AVPixelFormat scanned[] = {
        AV_PIX_FMT_NV12, AV_PIX_FMT_NV16, AV_PIX_FMT_NV24,
    };
    int n = 0;
    for (int i = 0; i < MP_ARRAY_SIZE(scanned); i++) {
        int imgfmt = pixfmt2imgfmt(scanned[i]);
        if (imgfmt)
            p->upload_formats[n++] = imgfmt;
    }
    p->upload_formats[n] = 0;
    p->upload = (struct mp_hwdec_ctx){
        .driver_name = "rkmpp",
        .av_device_ref = p->upload_device,
        .supported_formats = p->upload_formats,
        .hw_imgfmt = IMGFMT_DRMPRIME,
    };
    hwdec_devices_add(vo->hwdec_devs, &p->upload);
}

static int preinit(struct vo *vo)
{
    struct priv *p = vo->priv;

    const char *path = getenv("MEDIABOX_VIDEO_SOCKET");
    if (!path || !path[0])
        path = MBV_SOCKET;

    p->fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (p->fd < 0) {
        MP_ERR(vo, "socket: %s\n", strerror(errno));
        return -1;
    }

    struct sockaddr_un address = { .sun_family = AF_UNIX };
    if (snprintf(address.sun_path, sizeof(address.sun_path), "%s", path)
        >= (int)sizeof(address.sun_path)) {
        MP_ERR(vo, "soket yolu çok uzun: %s\n", path);
        close(p->fd);
        p->fd = -1;
        return -1;
    }
    if (connect(p->fd, (struct sockaddr *)&address, sizeof(address)) < 0) {
        /* The interface is what owns the panel. Without it there is nowhere to
         * draw, and saying which socket was tried is the difference between a
         * five minute diagnosis and an afternoon. */
        MP_ERR(vo, "MediaBox arayüzüne bağlanılamadı (%s): %s\n",
               path, strerror(errno));
        close(p->fd);
        p->fd = -1;
        return -1;
    }

    p->next_id = 1;
    if (mp_make_wakeup_pipe(p->wakeup_pipe) < 0) {
        MP_ERR(vo, "pipe: %s\n", strerror(errno));
        close(p->fd);
        p->fd = -1;
        return -1;
    }
    MP_INFO(vo, "MediaBox video düzlemine çiziliyor (%s)\n", path);
    const char *trace = getenv("MEDIABOX_VO_TRACE");
    if (trace && trace[0]) {
        p->trace = fopen(trace, "we");
        if (!p->trace)
            MP_WARN(vo, "%s açılamadı: %s\n", trace, strerror(errno));
    }
    open_display(vo);
    offer_upload(vo);
    return 0;
}

static int query_format(struct vo *vo, int format)
{
    /* Only frames with a dma-buf. A software-decoded frame is not taken
     * here: mpv uploads it into the device offer_upload names and hands it
     * over as DRM PRIME like the decoder's own. */
    struct priv *p = vo->priv;
    return format == IMGFMT_DRMPRIME || (p->vaapi && format == IMGFMT_VAAPI);
}

/* What the film says about itself, once per configuration.
 *
 * The plane's EOTF tells the display controller how to read the frame; this
 * tells the *television* what it is being sent, which is a different question
 * and a different property -- HDR_OUTPUT_METADATA on the connector, carrying
 * the CTA-861 Dynamic Range and Mastering InfoFrame. Kodi sets exactly these,
 * measured on this hardware; a player that sets none of them hands a PQ
 * picture to a set that is still being told it is SDR.
 *
 * Sent as its own message rather than on every frame: it changes when the
 * film changes and the interface keeps it until then. The frame message keeps
 * its size, so an interface that does not know this kind simply says so.
 */
static void send_hdr(struct vo *vo, const struct mp_image_params *params)
{
    struct priv *p = vo->priv;
    const struct pl_hdr_metadata *hdr = &params->color.hdr;

    uint32_t eotf;
    switch (params->color.transfer) {
    case PL_COLOR_TRC_PQ:  eotf = 2; break;
    case PL_COLOR_TRC_HLG: eotf = 3; break;
    default:               eotf = 0; break;
    }

    uint8_t message[MBV_MESSAGE];
    memset(message, 0, sizeof(message));
    put32(message + 0, MBV_MAGIC);
    put32(message + 4, MBV_HDR);
    put32(message + 8, eotf);
    put16(message + 12, cie(hdr->prim.red.x));
    put16(message + 14, cie(hdr->prim.red.y));
    put16(message + 16, cie(hdr->prim.green.x));
    put16(message + 18, cie(hdr->prim.green.y));
    put16(message + 20, cie(hdr->prim.blue.x));
    put16(message + 22, cie(hdr->prim.blue.y));
    put16(message + 24, cie(hdr->prim.white.x));
    put16(message + 26, cie(hdr->prim.white.y));
    /* The infoframe carries the peak in cd/m² and the floor in 0.0001 cd/m². */
    put16(message + 28, clamp16(hdr->max_luma));
    put16(message + 30, clamp16(hdr->min_luma * 10000.0f));
    put16(message + 32, clamp16(hdr->max_cll));
    put16(message + 34, clamp16(hdr->max_fall));

    if (p->fd >= 0 && send(p->fd, message, sizeof(message), MSG_NOSIGNAL) < 0)
        MP_WARN(vo, "HDR bilgisi gönderilemedi\n");
    else
        MP_VERBOSE(vo, "HDR bilgisi: eotf %u, tepe %u cd/m2, maxcll %u\n",
                   eotf, clamp16(hdr->max_luma), clamp16(hdr->max_cll));
}

static int reconfig(struct vo *vo, struct mp_image *img)
{
    struct priv *p = vo->priv;

    if (!query_format(vo, img->imgfmt)) {
        MP_ERR(vo, "donanım kod çözücüsünden gelmeyen bir kare: %s\n",
               mp_imgfmt_to_name(img->imgfmt));
        return VO_ERROR;
    }

    /* What the film should look like, not how it is stored. An anamorphic
     * transfer is 1920x1080 in the file and 2.39:1 on the television, and the
     * interface is the one that letterboxes it, so it has to be told. */
    mp_image_params_get_dsize(&img->params, &p->d_w, &p->d_h);
    p->colour = colour_flags(&img->params);
    p->sub_w = MPMIN(p->d_w, MBV_SUB_MAX_W);
    p->sub_h = p->d_w > 0 ? (int)((int64_t)p->d_h * p->sub_w / p->d_w) : 0;
    MP_VERBOSE(vo, "kare %dx%d, gösterim %dx%d, renk %u\n",
               img->params.w, img->params.h, p->d_w, p->d_h, p->colour);
    send_hdr(vo, &img->params);
    return 0;
}

/* The subtitle, when it is a picture.
 *
 * This output draws nothing, so the interface draws the subtitle -- and a text
 * subtitle it already does, from mpv's `sub-text`. A picture subtitle (a
 * Blu-ray's PGS, a DVD's VobSub) has no text: until this, the interface had
 * nothing to draw and listed it as "Resim (gösterilemez)".
 *
 * Kodi shows the same track on the same board. It decodes it to an RGBA image
 * and draws that on its GUI layer, over the video plane, scaled from the
 * film's own pixels to the rectangle the picture occupies (OverlayRenderer.cpp,
 * ALIGN_VIDEO: source to m_rd). This does the same with mpv's own pieces:
 * osd_render for the subtitle's bitmaps at the film's display size, and
 * mp_draw_sub_overlay -- what vo_dmabuf_wayland uses for its OSD surface --
 * to compose them into one premultiplied BGRA overlay that says which part of
 * it holds anything and whether it changed. Only the part that holds anything
 * goes over, in a memfd, and only when it changed: a subtitle is on screen
 * for seconds, the film's frames go by twenty-four times a second.
 *
 * Text subtitles are left out of the overlay: libass's bitmaps would draw the
 * same line the interface already draws. An empty message (width 0, no
 * descriptor) takes the picture off.
 *
 *      8  canvas width    16  x    24  width     32  stride
 *     12  canvas height   20  y    28  height    72  descriptors
 */
static void send_subtitle(struct vo *vo, double pts)
{
    struct priv *p = vo->priv;
    if (p->sub_w <= 0 || p->sub_h <= 0 || p->lost)
        return;

    struct mp_osd_res res = { .w = p->sub_w, .h = p->sub_h, .display_par = 1.0 };
    struct sub_bitmap_list *sbs = osd_render(vo->osd, res, pts, OSD_DRAW_SUB_ONLY,
                                             mp_draw_sub_formats);
    if (!sbs)
        return;

    int kept = 0;
    for (int n = 0; n < sbs->num_items; n++) {
        if (sbs->items[n]->format == SUBBITMAP_BGRA)
            sbs->items[kept++] = sbs->items[n];
    }
    sbs->num_items = kept;

    uint8_t message[MBV_MESSAGE];
    memset(message, 0, sizeof(message));
    put32(message + 0, MBV_MAGIC);
    put32(message + 4, MBV_SUBTITLE);
    put32(message + 8, p->sub_w);
    put32(message + 12, p->sub_h);

    if (!kept) {
        /* Nothing a picture: a text subtitle, or none. Said once. */
        if (p->sub_shown && send_message(vo, message, NULL, 0))
            p->sub_shown = false;
        goto done;
    }

    if (!p->sub_cache)
        p->sub_cache = mp_draw_sub_alloc(p, vo->global);
    struct mp_rect act[1], mod[1];
    int nact = 0, nmod = 0;
    struct mp_image *osd = mp_draw_sub_overlay(p->sub_cache, sbs, act, 1, &nact,
                                               mod, 1, &nmod);
    if (!osd || !nmod)
        goto done;

    if (!nact) {
        if (p->sub_shown && send_message(vo, message, NULL, 0))
            p->sub_shown = false;
        goto done;
    }

    struct mp_rect rc = act[0];
    int w = mp_rect_w(rc), h = mp_rect_h(rc);
    size_t stride = (size_t)w * 4;
    size_t size = stride * h;
    int fd = memfd_create("mediabox-subtitle", MFD_CLOEXEC);
    if (fd < 0 || ftruncate(fd, size) < 0) {
        MP_WARN(vo, "altyazı resmi için bellek ayrılamadı: %s\n", strerror(errno));
        if (fd >= 0)
            close(fd);
        goto done;
    }
    uint8_t *dst = mmap(NULL, size, PROT_WRITE, MAP_SHARED, fd, 0);
    if (dst == MAP_FAILED) {
        MP_WARN(vo, "altyazı resmi eşlenemedi: %s\n", strerror(errno));
        close(fd);
        goto done;
    }
    memcpy_pic(dst, mp_image_pixel_ptr(osd, 0, rc.x0, rc.y0), stride, h,
               stride, osd->stride[0]);
    munmap(dst, size);

    put32(message + 16, rc.x0);
    put32(message + 20, rc.y0);
    put32(message + 24, w);
    put32(message + 28, h);
    put32(message + 32, stride);
    put32(message + 72, 1);
    if (send_message(vo, message, &fd, 1))
        p->sub_shown = true;
    close(fd);

done:
    talloc_free(sbs);
}

/* A VA surface as dma-bufs, waited for until the decoder has finished with it
 * (AV_HWFRAME_MAP_READ: vaSyncSurface), without a copy. The mapping keeps the
 * surface. FFmpeg exports the luma and the chroma as a layer each (R8 and
 * GR88, libavutil/hwcontext_vaapi.c, vaapi_map_to_drm_esh); they are one
 * picture to the display, so they are put together again under the surface's
 * own format. NULL, and said, when it is not one the planes take. */
static AVFrame *map_vaapi(struct vo *vo, struct mp_image *mpi,
                          AVDRMLayerDescriptor *whole)
{
    uint32_t format = mpi->params.hw_subfmt == IMGFMT_NV12 ? DRM_FORMAT_NV12 :
                      mpi->params.hw_subfmt == IMGFMT_P010 ? DRM_FORMAT_P010 : 0;
    AVFrame *surface = format ? mp_image_to_av_frame(mpi) : NULL;
    AVFrame *mapped = surface ? av_frame_alloc() : NULL;
    int error = AVERROR(ENOSYS);
    if (mapped) {
        mapped->format = AV_PIX_FMT_DRM_PRIME;
        error = av_hwframe_map(mapped, surface,
                               AV_HWFRAME_MAP_READ | AV_HWFRAME_MAP_DIRECT);
    }
    av_frame_free(&surface);
    if (error < 0) {
        MP_ERR(vo, "VA yüzeyi (%s) dma-buf olarak verilemedi: %s\n",
               mp_imgfmt_to_name(mpi->params.hw_subfmt), av_err2str(error));
        av_frame_free(&mapped);
        return NULL;
    }

    const AVDRMFrameDescriptor *desc = (AVDRMFrameDescriptor *)mapped->data[0];
    *whole = (AVDRMLayerDescriptor){ .format = format };
    for (int l = 0; l < desc->nb_layers; l++) {
        for (int i = 0; i < desc->layers[l].nb_planes; i++) {
            if (whole->nb_planes < AV_DRM_MAX_PLANES)
                whole->planes[whole->nb_planes++] = desc->layers[l].planes[i];
        }
    }
    return mapped;
}

static bool draw_frame(struct vo *vo, struct vo_frame *frame)
{
    struct priv *p = vo->priv;

    drain_releases(vo);

    if (!frame->current)
        return VO_TRUE;

    /* Synced to the display, mpv asks for the same frame again on every vsync
     * it stays up. It is already on the panel; sending it again would only
     * import the same buffer once more. */
    if (display_sync(vo) && frame->repeat && !frame->redraw && p->nheld > 0) {
        send_subtitle(vo, frame->current->pts);
        return VO_TRUE;
    }

    struct mp_image *mpi = frame->current;
    AVDRMFrameDescriptor *desc = (AVDRMFrameDescriptor *)mpi->planes[0];
    AVDRMLayerDescriptor whole;
    AVFrame *mapped = NULL;
    if (mpi->imgfmt == IMGFMT_VAAPI) {
        mapped = map_vaapi(vo, mpi, &whole);
        if (!mapped)
            return VO_FALSE;
        desc = (AVDRMFrameDescriptor *)mapped->data[0];
    }
    if (!desc || desc->nb_layers < 1 || desc->nb_objects < 1) {
        MP_ERR(vo, "karede dma-buf tanımı yok\n");
        av_frame_free(&mapped);
        return VO_FALSE;
    }

    /* One layer: a whole picture. A decoder that split the luma and the chroma
     * into separate layers would need a framebuffer each and this display
     * controller shows one buffer per window, so it is refused here rather than
     * by an ioctl with a worse message. */
    if (desc->nb_layers > 1 && !mapped)
        MP_WARN(vo, "karede %d katman var, ilki kullanılıyor\n", desc->nb_layers);

    AVDRMLayerDescriptor *layer = mapped ? &whole : &desc->layers[0];
    int nplanes = MPMIN(layer->nb_planes, MBV_MAX_FDS);

    int fds[MBV_MAX_FDS];
    uint32_t pitches[4] = {0}, offsets[4] = {0};
    for (int i = 0; i < nplanes; i++) {
        int object = layer->planes[i].object_index;
        fds[i] = desc->objects[object].fd;
        pitches[i] = layer->planes[i].pitch;
        offsets[i] = layer->planes[i].offset;
    }
    uint64_t modifier = desc->objects[layer->planes[0].object_index].format_modifier;
    if (modifier == DRM_FORMAT_MOD_INVALID)
        modifier = 0; /* LINEAR: what MPP produces on this board. */

    /* All out: give the interface a moment to hand one back. If it does
     * not, this frame is the one that goes -- it was never on the panel. The
     * held ones stay held: any of them may be what the panel is reading, and
     * only the interface knows which. Releasing the oldest here, as this did,
     * let MPP decode into a buffer that could still be on the television. */
    if (p->nheld >= MBV_IN_FLIGHT)
        wait_releases(vo, MBV_FULL_WAIT_MS);
    if (p->nheld >= MBV_IN_FLIGHT) {
        p->dropped_full++;
        trace_frame(p, 'D', 0, mpi->pts);
        if (!p->said_full) {
            MP_WARN(vo, "arayüz kareleri geri vermiyor; yeni kare atlanıyor\n");
            p->said_full = true;
        }
        av_frame_free(&mapped);
        return VO_TRUE;
    }

    uint64_t id = p->next_id++;
    uint8_t message[MBV_MESSAGE];
    memset(message, 0, sizeof(message));
    put32(message + 0, MBV_MAGIC);
    put32(message + 4, MBV_FRAME);
    put64(message + 8, id);
    put32(message + 16, layer->format);
    put32(message + 20, mpi->params.w);
    put32(message + 24, mpi->params.h);
    put32(message + 28, nplanes);
    for (int i = 0; i < 4; i++) {
        put32(message + 32 + i * 4, pitches[i]);
        put32(message + 48 + i * 4, offsets[i]);
    }
    put64(message + 64, modifier);
    put32(message + 72, nplanes);
    put32(message + 76, p->colour);
    put32(message + 80, p->d_w > 0 ? (uint32_t)p->d_w : 0);
    put32(message + 84, p->d_h > 0 ? (uint32_t)p->d_h : 0);

    if (!send_message(vo, message, fds, nplanes)) {
        av_frame_free(&mapped);
        return VO_FALSE;
    }

    trace_frame(p, 'S', id, mpi->pts);

    /* Our own reference, held until the interface says the panel is finished
     * with it. This is the whole of the buffer protocol on this side. */
    p->held[p->nheld++] = (struct held){
        .id = id,
        .image = mp_image_new_ref(mpi),
        .mapped = mapped,
    };
    if (p->said_full) {
        MP_WARN(vo, "arayüz kareleri yeniden geri veriyor (%llu kare atlandı)\n",
                (unsigned long long)p->dropped_full);
        p->said_full = false;
    }

    send_subtitle(vo, mpi->pts);
    return VO_TRUE;
}

static void flip_page(struct vo *vo)
{
    /* Nothing to swap: the interface puts the frame on the panel at its next
     * vertical blank. Synced to the display, mpv needs this to return at that
     * blank (display_sync above); otherwise it returns at once, as always. */
    if (display_sync(vo))
        wait_vblank(vo);
}

/* Between frames -- paused, or waiting for the next one -- mpv sleeps here,
 * and the releases are read while it does. Read only in draw_frame, as they
 * were, a paused film or a decoder waiting for a free buffer kept every frame
 * the interface had already given back: MPP's pool emptied, the decoder
 * waited for a buffer, and no frame came to draw, so none was ever read. */
static void wait_events(struct vo *vo, int64_t until_time_ns)
{
    struct priv *p = vo->priv;
    struct pollfd fds[2] = {
        { .fd = p->wakeup_pipe[0], .events = POLLIN },
        { .fd = p->lost ? -1 : p->fd, .events = POLLIN },
    };
    int64_t wait_ns = until_time_ns - mp_time_ns();
    int64_t timeout_ns = MPCLAMP(wait_ns, 0, MP_TIME_S_TO_NS(10));
    mp_poll(fds, 2, timeout_ns);
    if (fds[0].revents & POLLIN)
        mp_flush_wakeup_pipe(p->wakeup_pipe[0]);
    if (fds[1].revents & (POLLIN | POLLHUP | POLLERR))
        drain_releases(vo);
}

static void wakeup(struct vo *vo)
{
    struct priv *p = vo->priv;
    if (p->wakeup_pipe[1] >= 0) {
        ssize_t written = write(p->wakeup_pipe[1], &(char){0}, 1);
        (void)written;
    }
}

static int control(struct vo *vo, uint32_t request, void *data)
{
    struct priv *p = vo->priv;
    if (request == VOCTRL_GET_DISPLAY_FPS && display_sync(vo) && p->display_fps > 0) {
        *(double *)data = p->display_fps;
        return VO_TRUE;
    }
    return VO_NOTIMPL;
}

static void uninit(struct vo *vo)
{
    struct priv *p = vo->priv;
    p->closing = true;
    if (p->fd < 0)
        return;

    /* Take the film off the panel before the process goes, so the interface
     * underneath is what the television shows again. Saying so is better than
     * letting the socket close: the interface does the same thing either way,
     * but only one of the two is a decision. */
    uint8_t message[MBV_MESSAGE];
    memset(message, 0, sizeof(message));
    put32(message + 0, MBV_MAGIC);
    put32(message + 4, MBV_STOP);
    /* The interface takes the plane off and then gives every frame back;
     * until it has, any of them may still be on the panel. */
    if (send_message(vo, message, NULL, 0)) {
        int64_t until = mp_time_ns() + MP_TIME_MS_TO_NS(MBV_STOP_WAIT_MS);
        while (p->nheld > 0 && !p->lost && mp_time_ns() < until)
            wait_releases(vo, MBV_FULL_WAIT_MS);
        if (p->nheld > 0)
            MP_WARN(vo, "arayüz %d kareyi geri vermeden kapanılıyor\n", p->nheld);
    }

    while (p->nheld > 0)
        release_held(p, 0);
    if (p->dropped_full)
        MP_WARN(vo, "arayüz dolu olduğu için %llu kare atlandı\n",
                (unsigned long long)p->dropped_full);

    if (p->drm >= 0)
        close(p->drm);
    if (p->trace)
        fclose(p->trace);
    for (int i = 0; i < 2; i++) {
        if (p->wakeup_pipe[i] >= 0)
            close(p->wakeup_pipe[i]);
    }
    close(p->fd);
    p->fd = -1;

    if (vo->hwdec_devs) {
        if (p->upload_device)
            hwdec_devices_remove(vo->hwdec_devs, &p->upload);
        hwdec_devices_destroy(vo->hwdec_devs);
        vo->hwdec_devs = NULL;
    }
    av_buffer_unref(&p->upload_device);
}

const struct vo_driver video_out_mediabox = {
    .description = "MediaBox video plane (Rockchip VOP2, zero copy)",
    .name = "mediabox",
    .preinit = preinit,
    .query_format = query_format,
    .reconfig2 = reconfig,
    .control = control,
    .draw_frame = draw_frame,
    .flip_page = flip_page,
    .wait_events = wait_events,
    .wakeup = wakeup,
    .uninit = uninit,
    .priv_size = sizeof(struct priv),
    /* wakeup() may come from another thread before preinit has made the
     * pipe; -1 is "not yet", where zero would be stdin. */
    .priv_defaults = &(const struct priv){
        .fd = -1,
        .drm = -1,
        .wakeup_pipe = {-1, -1},
    },
};
