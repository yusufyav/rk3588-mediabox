use super::{fmt_time, log_line};
use gtk::prelude::*;
use gtk::{gio, glib};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use webkit::prelude::WebViewExt;

pub(super) const CSS: &str = "
.yt-player-controls {
    background: linear-gradient(to bottom, transparent, rgba(0,0,0,0.92) 45%);
    color: white;
    padding: 12px 12px 6px;
}
.yt-player-controls button { color: white; }
.yt-player-controls button.caption-on { background: rgba(255,255,255,0.25); }
.yt-player-controls scale { padding: 4px 0; }
.yt-player-progress trough { min-height: 4px; background: rgba(255,255,255,0.42); }
.yt-player-progress highlight { background: #ff0033; }
.yt-player-progress slider { min-width: 12px; min-height: 12px; background: #ff0033; }
";

const IDLE: Duration = Duration::from_secs(3);
const SEEK_DELAY: Duration = Duration::from_millis(120);
const UPDATE_GRACE: Duration = Duration::from_millis(1200);

pub(super) fn command(view: &webkit::WebView, js: &str) {
    view.evaluate_javascript(
        &format!("{{const player=document.getElementById('movie_player')||window.player;if(player){{{js}}}}}"),
        None,
        None,
        gio::Cancellable::NONE,
        |_| {},
    );
}

pub(super) struct Osd {
    panel: gtk::Box,
    view: glib::WeakRef<webkit::WebView>,
    play: gtk::Button,
    mute: gtk::Button,
    captions: gtk::Button,
    fullscreen: gtk::Button,
    seek: gtk::Scale,
    volume: gtk::Scale,
    time: gtk::Label,
    speed: gtk::MenuButton,
    rates_box: gtk::Box,
    rates: RefCell<Vec<f64>>,
    rate: Cell<f64>,
    duration: Cell<f64>,
    playing: Cell<bool>,
    ready: Cell<bool>,
    watch: Cell<bool>,
    last_activity: Cell<Instant>,
    last_volume: Cell<Option<Instant>>,
    seek_sent: Cell<Option<Instant>>,
    pending_seek: Cell<Option<(Instant, f64)>>,
}

fn button(icon: &str, title: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(title)
        .css_classes(["flat"])
        .build()
}

fn time_text(current: f64, duration: f64) -> String {
    let current = fmt_time((current * 1e9) as u64);
    if duration > 0.0 {
        format!("{current} / {}", fmt_time((duration * 1e9) as u64))
    } else {
        current
    }
}

impl Osd {
    pub(super) fn new(
        holder: &gtk::Overlay,
        view: &webkit::WebView,
        toggle_fullscreen: impl Fn() + 'static,
    ) -> Rc<Self> {
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 2);
        panel.set_valign(gtk::Align::End);
        panel.add_css_class("yt-player-controls");
        panel.set_visible(false);

        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 0.1);
        seek.add_css_class("yt-player-progress");
        seek.set_draw_value(false);
        seek.set_tooltip_text(Some("İlerleme"));
        panel.append(&seek);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        panel.append(&row);
        let play = button("media-playback-start-symbolic", "Oynat");
        let mute = button("audio-volume-high-symbolic", "Sesi kapat");
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        volume.set_draw_value(false);
        volume.set_tooltip_text(Some("Ses düzeyi"));
        volume.set_width_request(80);
        let time = gtk::Label::new(Some("0:00"));
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let captions = gtk::Button::with_label("Altyazı");
        captions.add_css_class("flat");
        captions.set_tooltip_text(Some("Altyazıyı aç"));
        let speed = gtk::MenuButton::builder()
            .icon_name("emblem-system-symbolic")
            .tooltip_text("Oynatma hızı")
            .css_classes(["flat"])
            .build();
        let popover = gtk::Popover::new();
        let rates_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        popover.set_child(Some(&rates_box));
        speed.set_popover(Some(&popover));
        let fullscreen = gtk::Button::with_label("Tam ekran");
        fullscreen.add_css_class("flat");
        for child in [
            play.upcast_ref::<gtk::Widget>(),
            mute.upcast_ref(),
            volume.upcast_ref(),
            time.upcast_ref(),
            spacer.upcast_ref(),
            captions.upcast_ref(),
            speed.upcast_ref(),
            fullscreen.upcast_ref(),
        ] {
            row.append(child);
        }
        holder.add_overlay(&panel);
        let osd = Rc::new(Self {
            panel,
            view: view.downgrade(),
            play,
            mute,
            captions,
            fullscreen,
            seek,
            volume,
            time,
            speed,
            rates_box,
            rates: RefCell::new(Vec::new()),
            rate: Cell::new(0.0),
            duration: Cell::new(0.0),
            playing: Cell::new(false),
            ready: Cell::new(false),
            watch: Cell::new(true),
            last_activity: Cell::new(Instant::now()),
            last_volume: Cell::new(None),
            seek_sent: Cell::new(None),
            pending_seek: Cell::new(None),
        });

        for (control, js) in [
            (&osd.play, "if(player.getPlayerState()==1||player.getPlayerState()==3)player.pauseVideo();else player.playVideo();"),
            (&osd.mute, "if(player.isMuted()||player.getVolume()==0){if(player.getVolume()==0)player.setVolume(50);player.unMute();}else player.mute();"),
            (&osd.captions, "toggleCaptions();"),
        ] {
            let weak = Rc::downgrade(&osd);
            control.connect_clicked(move |_| {
                if let Some(osd) = weak.upgrade() {
                    osd.send(js);
                }
            });
        }
        let weak = Rc::downgrade(&osd);
        osd.fullscreen.connect_clicked(move |_| {
            if let Some(osd) = weak.upgrade() {
                osd.activity("fullscreen");
                toggle_fullscreen();
            }
        });
        let weak = Rc::downgrade(&osd);
        popover.connect_closed(move |_| {
            if let Some(osd) = weak.upgrade() {
                osd.activity("settings");
            }
        });
        let weak = Rc::downgrade(&osd);
        osd.seek.connect_change_value(move |_, _, percent| {
            if let Some(osd) = weak.upgrade() {
                osd.activity("seek");
                let duration = osd.duration.get();
                let position = percent.clamp(0.0, 100.0) / 100.0 * duration;
                osd.time.set_label(&time_text(position, duration));
                osd.pending_seek.set(Some((Instant::now(), position)));
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&osd);
        osd.volume.connect_change_value(move |_, _, value| {
            if let Some(osd) = weak.upgrade() {
                osd.last_volume.set(Some(Instant::now()));
                let volume = value.round().clamp(0.0, 100.0);
                osd.send(&format!(
                    "player.setVolume({volume});if({volume}>0)player.unMute();"
                ));
            }
            glib::Propagation::Proceed
        });
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&osd);
        let pointer = Cell::new(None);
        motion.connect_motion(move |_, x, y| {
            // GTK can deliver motion at the same coordinates when widgets are redrawn.
            if pointer.replace(Some((x, y))) != Some((x, y)) {
                if let Some(osd) = weak.upgrade() {
                    osd.activity("pointer");
                }
            }
        });
        holder.add_controller(motion);
        let weak = Rc::downgrade(&osd);
        glib::timeout_add_local(Duration::from_millis(60), move || {
            let Some(osd) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if let Some((time, position)) = osd.pending_seek.get() {
                if time.elapsed() >= SEEK_DELAY {
                    osd.pending_seek.set(None);
                    osd.seek_sent.set(Some(Instant::now()));
                    osd.send(&format!("player.seekTo({position},true);"));
                }
            }
            osd.refresh_visibility("idle");
            glib::ControlFlow::Continue
        });
        osd
    }

    fn send(&self, js: &str) {
        self.activity("control");
        if let Some(view) = self.view.upgrade() {
            command(&view, js);
        }
    }

    fn refresh_visibility(&self, reason: &str) {
        let shown = self.ready.get()
            && self.watch.get()
            && (!self.playing.get()
                || self.last_activity.get().elapsed() < IDLE
                || self.speed.is_active());
        if shown == self.panel.is_visible() {
            return;
        }
        if !shown && self.panel.focus_child().is_some() {
            if let Some(view) = self.view.upgrade() {
                view.grab_focus();
            }
        }
        self.panel.set_visible(shown);
        log_line(json!({"event": "gtk-osd", "shown": shown, "reason": reason}));
    }

    pub(super) fn activity(&self, reason: &str) {
        self.last_activity.set(Instant::now());
        self.refresh_visibility(reason);
    }

    pub(super) fn set_watch(&self, watch: bool) {
        self.watch.set(watch);
        if !watch {
            self.speed.popdown();
        }
        self.activity("watch");
    }

    pub(super) fn set_ready(&self, ready: bool) {
        self.ready.set(ready);
        self.activity("ready");
    }

    pub(super) fn set_fullscreen(&self, on: bool) {
        self.fullscreen.set_label(if on {
            "Tam ekrandan çık"
        } else {
            "Tam ekran"
        });
        self.activity("fullscreen");
    }

    pub(super) fn update(self: &Rc<Self>, v: &Value) {
        if let Some(state) = v["state"].as_i64() {
            let playing = state == 1;
            if playing != self.playing.replace(playing) {
                self.activity("state");
            }
            let pause = playing || state == 3;
            self.play.set_icon_name(if pause {
                "media-playback-pause-symbolic"
            } else {
                "media-playback-start-symbolic"
            });
            self.play
                .set_tooltip_text(Some(if pause { "Duraklat" } else { "Oynat" }));
        }
        if let Some(duration) = v["duration"].as_f64() {
            self.duration.set(duration);
            self.seek.set_sensitive(duration > 0.0);
            if self.pending_seek.get().is_none()
                && !self
                    .seek_sent
                    .get()
                    .is_some_and(|t| t.elapsed() < UPDATE_GRACE)
            {
                let t = v["t"].as_f64().unwrap_or(0.0);
                self.seek.set_value(if duration > 0.0 {
                    t / duration * 100.0
                } else {
                    0.0
                });
                self.time.set_label(&time_text(t, duration));
            }
        }
        if let (Some(volume), Some(muted)) = (v["volume"].as_f64(), v["muted"].as_bool()) {
            if !self
                .last_volume
                .get()
                .is_some_and(|t| t.elapsed() < UPDATE_GRACE)
            {
                self.volume.set_value(volume);
            }
            let silent = muted || volume == 0.0;
            self.mute.set_icon_name(if silent {
                "audio-volume-muted-symbolic"
            } else {
                "audio-volume-high-symbolic"
            });
            self.mute
                .set_tooltip_text(Some(if silent { "Sesi aç" } else { "Sesi kapat" }));
        }
        if let Some(on) = v["cc"].as_bool() {
            if on {
                self.captions.add_css_class("caption-on");
            } else {
                self.captions.remove_css_class("caption-on");
            }
            self.captions.set_tooltip_text(Some(if on {
                "Altyazıyı kapat"
            } else {
                "Altyazıyı aç"
            }));
        }
        if let Some(rates) = v["rates"].as_array() {
            let rates: Vec<_> = rates
                .iter()
                .filter_map(Value::as_f64)
                .filter(|r| *r > 0.0)
                .collect();
            let rate = v["rate"].as_f64().unwrap_or(1.0);
            if *self.rates.borrow() != rates || rate != self.rate.get() {
                self.update_rates(&rates, rate);
                self.rates.replace(rates);
                self.rate.set(rate);
            }
        }
    }

    fn update_rates(self: &Rc<Self>, rates: &[f64], selected: f64) {
        while let Some(child) = self.rates_box.first_child() {
            self.rates_box.remove(&child);
        }
        self.speed.set_sensitive(rates.len() > 1);
        for &rate in rates {
            let label = if selected == rate {
                format!("✓  {rate}×")
            } else {
                format!("     {rate}×")
            };
            let button = gtk::Button::with_label(&label);
            button.add_css_class("flat");
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(osd) = weak.upgrade() {
                    osd.send(&format!("player.setPlaybackRate({rate});"));
                    osd.speed.popdown();
                }
            });
            self.rates_box.append(&button);
        }
    }
}
