# When the panel rests

One policy for the whole box, in `mediaboxd-rs` (`src/power.rs`). The
interface, Kodi and the browser keep no clocks of their own for it. Nothing
looks at the picture: no framebuffer, CRC or writeback is read. What is known
is who used the box last and whether something is playing.

    user activity + idle waits + playback inhibitor + display policy

| state | meaning |
|---|---|
| `active` | somebody is using the box |
| `idle` | nobody is; the waits are running |
| `inhibited` | something is playing; the waits are not running |
| `screensaver` | the interface is covered |
| `display_sleep` | the television said it is in standby |
| `unknown` | what is on the panel could not be read; treated as playing |

`Machine` is the policy: plain state and the clock it is given. `run` sleeps
until its next deadline or until something is said. There is no tick; the
clock is monotonic.

## Use

| input | said by |
|---|---|
| USB and Bluetooth keyboard, mouse, infrared, game controller | `mediabox-tv`, which grabs them: `power_activity`, at most every 10 s |
| HDMI-CEC remote, the phone's remote | the daemon's own input bus |
| anything in the browser | its compositor, over `ext-idle-notify-v1` |
| anything in Kodi | `System.IdleTime`, asked when a wait runs out |

`power_activity` carries nothing: not which key, nor which device. A held
key's repeats, a mouse that shakes on its desk (under 6 px in a second) and a
controller's stick that does not come back to its middle are nobody.

## Playing

| owner | holds the panel on |
|---|---|
| films and live television | `playback::Supervisor`: a film that is not paused, a channel whatever its signal, one being opened |
| Kodi | its player list and notifications; its music counts |
| browser | the compositor: input, or an idle inhibitor, which Chromium takes while a video with sound plays |

What cannot be read is `unknown` and holds the panel on. Each owner's word
belongs to a *session*, a number that changes at every handover
(`DisplayTransition::on_begin`): an earlier owner's late answer is dropped and
its hold goes with it. An answer that a notification overtook is dropped the
same way, and Kodi not answering is asked again. When a hold is released the waits begin from there, not
from the last key.

Before either step is taken what was believed is checked once more: who has
the display, whether a sound card is running (`/proc/asound`), whether a video
decoder works for two seconds (`/proc/interrupts`), and under the browser
whether it uses 1.5 % of a core over ten. That last is for a video
without sound that Chromium decodes itself, for which it takes no inhibitor and
moves no decoder: drawing one costs 18-46 % at 640x360, 25 Hz,
and 2.4-3.7 % at one picture a second, against 0-1 % for a still page
(measured on the Plus, 2026-12-17). A player left by an earlier daemon is asked
whether it plays. What cannot be read counts as playing.

## Screensaver

Drawn by the interface over itself (`ui/cover.slint`, `ui/quiet/cover.slint`),
only while it holds the display. The panel stays powered; it is not sleep and
is not called it. The press that takes it away does nothing else, and neither
does its release. An interface that was used since the daemon last heard
refuses the cover.

Nothing is drawn over Kodi or the browser.

## Display sleep

`<Standby>` to the television, over HDMI-CEC, and only while it is known to be
showing this box: `active_source` is `us`. A television on another input, or
of which that is not known, is left alone. A key of its own remote arriving
over CEC is enough to know. Both are looked at again right before every
attempt to send it, with whatever was pressed or began to play meanwhile.
Eight seconds later it is asked for its power status, three times at most:
only its own yes is shown as asleep, and one that is on, or will not say, is
reported. Waking is `<Image View On>` and `<Active Source>`, and until it is
done every press lands on the cover. One that fails is tried again at the next
press for as long as the television says it sleeps; one that says nothing is
tried twice, and then the cover goes, as it may be on. `rested` in the CEC session is for a daemon that
restarts: it asks the television again.

A display without CEC is `Desteklenmiyor`. The display controller's own switch
(`ACTIVE=0`) is not used: only the DRM master can commit it, each owner would
need its own, and what it does to SCDC scrambling, HDMI audio and HDR on links
above 340 MHz has not been measured on this hardware. Neither is the connector
switched through sysfs, nor a black screen reported as sleep.

## Limits

- Over Kodi and the browser there is no screensaver: only sleep.
- Kodi's keyboard and its infrared are its own, and the kernel gives it the
  CEC remote too. Asleep under it, it is asked
  every 2 s whether somebody is back, and the key that wakes the television
  also reaches Kodi. The same key in the browser reaches the page. A press
  over CEC (but for Kodi) or from the phone is spent on waking.
- The compositor has one word for input and for a video, so the browser shows
  as `active` while one plays, and "Oynatma sırasında ekranı açık tut" turned
  off does not let it sleep.
- A page that keeps moving -- a news site's advertisements -- cannot be told
  from a video without sound, and holds the panel on as one.
- No film record survives a daemon restart. A film left playing over one is
  held on by the last check alone: its player, its sound or its decoder.

## Settings

`/var/lib/mediabox/power.json`, written whole and renamed into place, before
it is in force. Clients send the one setting they change, never the rest. A field that is missing or that this build does not know is
the default's. The two waits never contradict: changing one moves the other.

| setting | default |
|---|---|
| `screensaver` | on |
| `screensaver_minutes` | 15 (5, 10, 15, 30, 60) |
| `screensaver_style` | `clock` (`black`) |
| `display_sleep_minutes` | 30 (0, 15, 30, 60, 120) |
| `keep_on_while_playing` | on; off, a film may be slept over but is never covered |

Ayarlar > Güç on both faces, the web interface, and:

    mediaboxctl power status
    mediaboxctl power set screensaver 10
    mediaboxctl power set sleep off

For a test on the device, `MEDIABOX_POWER_MINUTE_MS` in a drop-in under `/run`
shortens the settings' minute; the kept settings are not touched.
