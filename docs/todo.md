# To do

Open items that were measured but not yet fixed. Each says what was seen,
what was measured, and what was not established.

## A sink that comes back after a hot-plug can get no picture (HDMI 2.0 scrambling)

**Seen** on the Plus, 2026-09-29, monitor on HDMI-A-1 at 2560x1440p144
(TMDS 583.6 MHz, RGB 8-bit): the sink dropped HPD for about a second at
15:59:16 (`the sink changed (HDMI-A-1 … -> ekran yok)` and back);
`mediabox-display-changed` restarted the interface, which kept the lit display
(`took back the display device kept across the last stop`) and did not
modeset. The monitor said "no HDMI signal" while the box reported
`connected`, DPMS `On`, VP0 active at 2560x1440p144.

**Measured** over DDC (`/dev/i2c-9` = fde80000.hdmi, SCDC at 0x54):

| | expected at 583.6 MHz | read |
|---|---|---|
| `0x20` TMDS_Config | `0x03` (scrambling, clock ratio 1/40) | `0x00` |
| `0x21` Scrambler_Status | `0x01` | `0x00` |
| `0x40` Status_Flags_0 (clock, ch0–2 lock) | `0x0f` | `0x00` |

dmesg had no modeset after boot (last `Update mode to 2560x1440p144` at
14:30:08). Writing `0x20 = 0x03` by hand did not bring the clock back
(`0x40` stayed `0x00`), so the SCDC state is not the whole story: the
transmitter is probably not driving TMDS after the sink's HPD cycle either.
The picture came back at 16:22 after two further HPD cycles from the sink
(`0x21 = 0x01`, `0x40 = 0x0f`), again with no modeset in dmesg.

**Reproduced** at 16:23:24: switching the monitor's input source in its own
menu is an HPD cycle, and afterwards SCDC read `0x00 0x00 0x01` (clock seen,
no lock, no scrambling) with no modeset in dmesg. The drop at 15:59:16 was most
likely the same kind of event from the monitor's side. A normal thing to do
with a monitor must not cost the picture.

**Recovered without a permanent change** at 16:26 through the product's own
self-reverting trial (`output_try` 2560x1440p59.95, not kept): the trial's
modeset at 241.5 MHz locked (`0x00 0x00 0x0f`), and the modeset back to
2560x1440p144 fifteen seconds later programmed SCDC again (`0x03 0x01 0x0f`).
A full modeset of the same mode is enough; restarting the interface is not,
because it takes over the lit display without one.

**Not established:** whether the vendor dw-hdmi-qp HPD path is meant to
re-enable TMDS and SCDC by itself on a same-sink reconnect (a kernel fault) or
whether user space has to. Modes below 340 MHz need no scrambling and are
probably not affected; not measured.

**To do:** after a hot-plug of the same sink, when the interface keeps the lit
display without a modeset, check that the sink is locked (SCDC `0x40`, above
340 MHz also `0x21`) and force a full modeset of the same mode if it is not.

## Quiet OS review: closing state, 2026-12-17 (the Plus at 10.27.27.36)

From the code review of 2026-12-16, on `fix/quietos-local-improvements`, one
commit over `main`. It is merged only on the user's word.

CLOSED: code and the checks it needs are done. CODE VERIFIED: code, automatic
tests and Codex; the failure itself was not tried on the device. DEFERRED: the
code is done, and what it is for could not be checked safely on the hardware.
OPEN: a confirmed fault, not fixed -- none.

| ID | What | State | Not tried on the device |
|---|---|---|---|
| S2-01 | Channel list written by one hand | CLOSED | |
| S2-02 | A scan that fails or is cancelled | CLOSED | a scan with no lock; scanned rows on a carrier that does not lock |
| S2-12 | Number pad in the scan form | CLOSED | |
| S2-17 | The scan form's signal reading ends | CLOSED | |
| S2-16 | Number entry under a new channel list | CODE VERIFIED | a list arriving while a number is typed |
| S2-09 | Favourites and last channel kept in order | CODE VERIFIED | presses in quick succession, a disk that refuses |
| S2-13 | A refused channel setup setting | CODE VERIFIED | a refusal |
| S2-06 | A refused HDMI-CEC or light setting | CODE VERIFIED | a refusal |
| S2-32 | A television command that fails | CODE VERIFIED | a failed command |
| S2-15 | A fan curve half saved | CODE VERIFIED | a failed save |
| S2-14 | What a fan reset says | CODE VERIFIED | a reset |
| S2-05 | Joining and forgetting a network | CODE VERIFIED | a real join, a real forget, their failures |
| S2-04 | Wi-Fi switched off stays off | DEFERRED | all of it: needs Ethernet and a reboot |

### Done

**WP-01, Live TV channel list integrity (S2-01, S2-02).** `mediaboxd-rs`
`live.rs`, `mediabox-dvb` `service.rs`.

- Every read-modify-write of `/var/lib/mediabox/live-guide.json` goes through
  `change_guide` (one lock, never held across an await). `keep_guide` writes a
  temp file of its own (`create_new`, 0640), fsyncs it and the directory, and
  renames it; a failed write leaves the old list. A list that is there but
  cannot be read is not replaced by an empty one.
- A scan writes nothing while it runs: its steps go into a `ScanDraft` and are
  played over the list as it is when the scan ends. Nothing is written when no
  carrier locked (`no_lock`), when the scan is cancelled (a cancel after the
  commit has started is refused), or when the receiver is lost. A rescan
  renews only the carriers that locked with a whole SDT; a partial SDT only
  adds; rows a neighbour's lock gave are taken back from the draft.
- `select.json` carries `seq`; the receiver writes the `select_seq` it last
  applied into `guide.json`. A scan and the guide update take a guide only
  for their own selection. After a USB reconnect onto the start transponder
  while another was selected, the guide is marked `u64::MAX` (it matches no
  selection) until the next select, which then always retunes. The reconnect
  itself behaves as before.
- Verified: `cargo test -p mediaboxd-rs` 324 passed, `-p mediabox-dvb` 77+1+1.
  Codex, 10 rounds, last: "WP-01 bloke edici bulgu: yok". On the device,
  driven through the daemon socket (not through the interface):
  1. Full rescan cancelled at carrier 3/44: list byte for byte the same.
  2. Manual scan, 12380 V: 1 channel added, nothing removed, TKGS 590 -> 590.
     16 TKGS rows had a missing ONID filled in.
  3. Full rescan: 189 s, 37/44 carriers locked, 64 channels added, none
     removed. No known field was overwritten; only missing ONID (511 rows)
     and TSID (362 rows) were filled in.
- Not verified on hardware: keeping scanned rows on a carrier that does not
  lock (no scanned rows existed on the 7 that did not), and a scan with no
  lock at all (the antenna was not touched). Both are covered by tests only.
  How the setup screen shows these outcomes is not verified.
- The channel list was put back after the tests: byte for byte the backup
  `/root/mediabox-verify/quietos-s2/t1-cancel-20261216T172157Z/live-guide.json`
  (sha256 `a36891df…`, 590 TKGS, 0 scanned). The list the tests left is kept
  as `/root/mediabox-verify/quietos-s2/after-tests-live-guide.json`.

**WP-02, Live TV interface (S2-16, S2-17, S2-13, S2-09, S2-12).**
`mediabox-tv` `screens/live.rs`, `main.rs`, `pointer.rs`, `ui/live.slint`,
`ui/app.slint`.

- S2-16: a new channel list under the number entry is matched again against
  what was typed; the chosen channel stays chosen, also when the new order
  puts it past the eight rows shown.
- S2-17: the scan form's signal reading ends when the form is not on the
  screen (Home, live left) or names no carrier. Requests go through one
  ordered queue, each limited to 15 s; a late reading is not shown.
- S2-13: a refused TKGS/DiSEqC setting puts the value before back at once,
  the row says "· kaydedilemedi", and a notice says why.
- S2-09: `live-tv.json` (favourites, last channel) is written by the
  interface's ordered writer (`prefs::write_in_background`).
- S2-12: Ok or a click on Frekans / Sembol oranı opens a number pad beside
  the manual form (1–9, Sil 0 Tamam, the Ethernet address pad's layout
  without the dot). Its look was approved by the user on
  2026-12-17.
- The end of a signal reading is sent next, not behind every reading waiting,
  and up to three times if it does not reach the daemon. A reading is shown
  only on the carrier it is of, and the daemon gives none while the receiver
  is being moved. Left: for up to one measuring interval after the new lock
  the receiver may still say the last carrier's strength.
- Verified: `cargo test` in `rust/crates/mediabox-tv` 692 passed on the final
  tree. Codex, closing check: no blocking finding.
- On the Plus, 3840x2160, 2026-12-17: the pad opens on 1; 1-2-3-3-6-5 gives
  12336 (the sixth digit is not taken); Sil gives 1233; the edges hold; Back
  closes it with 12226 unchanged; 11385 and Tamam put 11385 in the form, and
  the receiver moved to it. Leaving the form put the receiver back on
  12226 V, which locked again (S2-17, from the receiver's journal).
  Screenshots: `/var/tmp/rk3588-mediabox/logs/quietos-s2/shots/final/`.
  S2-13 and S2-09 were not tried on the device.
- Known, low: the stream monitor (`M`) covers the top edge of the pad's "3".

**WP-03, CEC and fan (S2-06, S2-32, S2-15, S2-14).** `mediabox-tv` `main.rs`,
`mediaboxd-rs` `fan.rs`.

- S2-06: a refused HDMI-CEC or light setting goes back at once to what the
  daemon last kept, and a notice says why. Changes go one at a time in the
  order pressed, each limited to 15 s. A status asked for before a press or an
  answer does not draw over it.
- S2-32: "TV'yi aç" and "TV'yi kapat" (settings and the power menu) say when
  the command could not be sent. The first line says the command is being sent,
  not that the television is turning on or off: nothing confirms that.
- S2-15: the overlay, a copy of the old one and the record are all written out
  before any takes its place; if the record cannot, the old overlay goes back.
  An overlay that cannot be read refuses the save. Left: power lost between
  the two renames, and a disk that turns read-only between them (the message
  says so).
- S2-14: the notices say "Varsayılan fan eğrisi", which is what a reset saves
  (`FanCurve::product_default`), not "Kartın kendi eğrisi".
- The two faces share this code. The web page already behaved so.
- Verified: `mediaboxd-rs` 325 + 3, `mediabox-core` 80, `mediabox-tv` 692
  passed. With the overlay's return taken out, the new fan test fails. Codex:
  six findings in the first round, all fixed; closing check: none blocking.
- **Not verified on the device**: a refused setting, a television command that
  fails, a failed save and a reset. They need a fault, a television command or
  a fan curve change; none was made. The curve files are unchanged.

**WP-04, Wi-Fi (S2-04, S2-05).** `mediaboxd-rs` `wireless.rs`, `staged.rs`
(the staged writing of S2-15, shared), `packaging/mediabox-wireless-up`.

- S2-04: the choice was in rfkill only, which the boot script unblocks, and
  systemd-rfkill is masked on purpose. Off is now kept in
  `/var/lib/mediabox/wifi-off`. The boot script keeps the order the chip needs
  (Wi-Fi, its interface, Bluetooth) and blocks Wi-Fi after the interface has
  had its time, so the radio is on for a moment at boot. Off that cannot be
  written is refused; switching on or joining a network takes the file away.
- S2-05: the network list, the hidden ones and the netplan file were written
  one by one, and not atomically. All three change together or none does, and
  a failed join puts all three back. Forget says when the running connection
  could not be taken out. netplan's own error text, which can quote a key, is
  neither shown nor logged.
- Left: power lost between the renames.
- Verified without touching the network: `mediaboxd-rs` 328 + 3 passed; host
  tests run the boot script with stand-in commands. Codex: three findings,
  fixed; recheck: none blocking.
- **Not installed.** To check with Ethernet plugged in: install, switch Wi-Fi
  off, reboot, see it off and Bluetooth on; switch it on and see it rejoin;
  join with a wrong password; forget a network.

### Installed on the Plus, and the commit

Installed with `scripts/deploy-mediabox-v3.sh --only …`:

| Binary | sha256 | Built from |
|---|---|---|
| `mediaboxd-rs` | `769f4a3b…` | this branch before WP-04 |
| `mediabox-dvb` | `94aba519…` | this commit |
| `mediabox-tv` | `8005ba5b…` | this commit |

So the daemon and `mediabox-wireless-up` on the device do not have WP-04. The
interface changed only in a test since. The web page was not installed: only a
comment changed in it. The rollback
copies the deploy script wrote, newest first:

- `/opt/rk3588-mediabox/rollback/only-20261216T233516Z/rollback.sh`
  (`mediabox-tv`, `mediaboxd-rs`: back to the daemon and the
  interface of 2026-12-16)
- `/opt/rk3588-mediabox/rollback/only-20261216T181737Z/rollback.sh` (`mediabox-tv`)
- `only-20261216T180946Z` and `only-20261216T174955Z` (earlier `mediabox-tv`)
- `only-20261216T165534Z` (`mediaboxd-rs`, `mediabox-dvb`)

Each puts back the files it replaced, after checking its own `SHA256SUMS`.
To put a channel list back: stop `mediaboxd-rs`; `install -m 0640 -o root
-g root <backup> /var/lib/mediabox/.live-guide.json.restore`; `mv` it over
`live-guide.json`; start `mediaboxd-rs`. This was drilled and done once.
Backups and the helper scripts (`guidecmp.py`, `backup.sh`, `drive.py`) are
in `/root/mediabox-verify/quietos-s2/`.

### What went wrong in the physical tests

- The interface closed once (2026-12-16 20:52:17). Not a fault: a `back` had
  left live TV, and the next keys, Ok last, opened Home's Kodi tile. systemd
  stopped the interface for `kodi.service`, it left cleanly (position kept,
  settings written), and `mediabox-handback` was run by hand at 20:53:45.
  No crash, and `mediabox-handback` is as on `main`.
- `mediabox-tv-drive` finds the interface with `pgrep -f
  /opt/rk3588-mediabox/bin/mediabox-tv`. A shell whose command line has that
  path can be the one signalled; that ended an ssh session. Drive it from a
  script file.
- 912 MEZZO HD did not open: "Kanal açılamadı (no-rate)", twice. It is
  encrypted: the receiver locked (13.3 dB, no continuity error) and the stream
  flowed, its SDT says `free_ca_mode` true, and the interface said the channel
  is scrambled. With no readable picture header there is no frame rate, and
  the gate gives up after 10 s, as meant; `live_gate.rs` is as on `main`.
  The TKGS row says it is free, which is the list's error.
- The live menu closes after 7 s (`MENU_SHOW`): keys sent by separate
  commands can land on the channel instead (one channel change happened).

### Still to do by hand

- TV power commands, a fan curve change and anything that can cut the
  connection need the user's go-ahead first.
- S2-04 and S2-05 on the device need Ethernet plugged in. On 2026-12-17 both
  ports of the Plus were down and it was on Wi-Fi only.
- Still to try by hand on the device: skipping the opening with a keyboard,
  Backspace held down, a long Ok under a dialog, a mouse click on a Bluetooth
  row while the list changes, and the fan itself. MX Master 3S, ROG AZOTH and
  UR02 were paired but not connected.
- The technical debts C-14 and C-12 are below; they are not part of this
  branch's packages.

### Before starting on another machine

1. `git fetch origin`. Check that `origin/fix/quietos-local-improvements` is
   this commit and `origin/main` is still `48ee531`.
2. Find the Plus. Its address changed from .24 to .36 on this network. The
   host key alias `opi5plus-vendor` in `~/.ssh/known_hosts` here is stale;
   `root@10.27.27.36` matches the device's key.
3. Read the running binaries' `/proc/<pid>/exe` sha256 against the table
   above. `live-guide.json` is not `a36891df…` any more: live TV adds what it
   learns of a multiplex. `guidecmp.py diff` must say 590 TKGS, none gone,
   none changed, settings the same (so on 2026-12-17).
4. Use the pinned wasm-bindgen (`MEDIABOX_WASM_BINDGEN`, see `CLAUDE.md`) for
   a deploy. The deploy restarts what it installs; ask first if something is
   playing.
5. The table above says what is left to try on the device.

## A debrid download server that stops taking connections fails the opening

**Seen** on the Plus, 2026-12-22 23:35:29 and 23:35:56: the same AVI (MPEG-4
Part 2) did not open twice in the product's player. The worker's relay to
`42-4.download.real-debrid.com` (94.140.5.5) timed out on a ranged read after
the first one had answered (`range=bytes=4610- failed: timed out`), then on
the second opening could not connect at all (`no address of the host took the
connection (94.140.5.5: timed out; 94.140.5.5: timed out)`). The interface gave
up with `no frame in 25s`. The same file played at 23:37:12 (hardware decode,
23.976 Hz). Measured afterwards, from the Plus and from the developer's
machine: that server connects in 50 ms (403 without a token). The name
resolved every time; DNS had no part in it.

**Not done:**
- The relay tries the one server once. It does not ask the addon/debrid
  service again for a fresh link (often another server) when that server
  stops taking connections.
- What the person sees is the generic "no picture"; nothing says the debrid
  server is not answering.

**Not established:** how Stremio/Kodi behave on the same stall. The Kodi
opening at 23:36:30 came after the server had recovered.

## Resolver answers lost between the Pi-hole and systemd-resolved

**Seen** 2026-12-22 23:30:20–46: a source host did not resolve (`EAI_AGAIN`)
for 26 s and the opening failed (`PROBE_FAILED`, open budget spent). The
Pi-hole log answers every query at once; the Plus asks again every 5 s.
systemd-resolved (`127.0.0.53`) counts 16 timeouts this boot. Wi-Fi at the
time: −48 dBm, no receive errors, UDP error counters 0. Whether the reply
reaches the box is not established: a capture of the DNS packets both ways was
started on the Plus, and its log (in `/run`) is gone without a result noted.

**Seen again** 2026-12-24 20:46:58–47:44: `git` on the Plus could not resolve
github.com; the Pi-hole answered its queries every 5 s from the cache. Minutes
later (20:51–20:53) one SSH connection from the developer's machine stood
still with both ends retransmitting (backoff 8 and 9, nothing acknowledged),
while other SSH connections and ping between the same two hosts worked at the
same moment. So single flows are lost on this network, not only DNS. Wi-Fi:
−46 dBm, 5180 MHz, 160 MHz HE. Which hop drops them (the box's Wi-Fi driver,
the access point) is not established.

## An HDR film's opening, the rest

The opening now goes out in one commit (mode, YCbCr 4:2:2 10-bit and HDR10
together; ftrace 2026-12-22). Still open: the film's end still changes the
wire twice (SDR at 24 Hz, then the mode back to 60 Hz, 13 ms apart); the sink
swap test (two sinks, two ports, cold and hot plug). In Kodi (`0015`, `0016`)
one opening was measured, 11 s of film on 2026-12-24: one mode change, the
sound opened once. A longer viewing was not.

## The board after a return from Kodi, and the account's status

Installed on the Plus on 2026-12-24. **Not measured there:** the board reached
by Back from the title's page after Kodi ("İzlemeye devam edin" there, no empty
shelf), and the home screen in a real loss of the internet.

**Not done:**
- The web interface shows 0 addons for a status that is still pending
  (`addonCount: null`, a first answer slower than 3 s) and does not ask again
  until the page is opened anew.
- The full status read after an OpenSubtitles setting is changed is not held
  to the account it was asked under (`account_era`), as the poll is.

## An external subtitle can come on after the choice has changed (C-14)

**Seen** in the code, not on a screen; in `main` (48ee531) as well.

`Subtitles::put_on` waits for the file from the media worker, up to 30 s for
each candidate, and then selects it without asking whether it is still wanted.
Two changes of the preferred language no longer get in each other's way
(`Subtitles::catch_up`). Left:

- a preference changed while a film starts: `settle` takes its copy of the
  preferences before it asks for the candidates;
- a subtitle picked by hand while the automatic one is still loading.

**To do:** ask again, after the wait and before `select_subtitle`, whether the
film, the preference and `film.manual` are as they were.

## A refresh setting the display refuses late is kept (C-12)

**Seen** in the code; in `main` as well. `Output::set_matching` writes the
setting and answers before the display's owner has committed the mode; a
refusal that comes later through `Output::owner_report` does not take the
setting back. One refused at once is taken back.

**To do:** tie the answer, or the taking back, to the owner's report on that
request.

## A cold boot stays at 60 Hz on a 144 Hz monitor

**Seen** on the Plus, 2026-12-16, HP X27q on HDMI-A-1: after a cold boot the
mode is 2560x1440p60 (YUV 8-bit); once the interface is restarted it is
2560x1440p144 (RGB 8-bit), read in `/sys/kernel/debug/dri/0/summary`.

**Not established:** who sets the first mode and why the interface keeps it.
Not looked into.
