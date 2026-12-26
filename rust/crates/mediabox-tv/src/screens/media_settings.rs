//! "Filmler ve Diziler > Ayarlar": the catalogue's own settings, and the
//! player's, laid out as stremio-web's settings are.
//!
//! The page is the reference's (stremio-web `routes/Settings`, measured on
//! web.stremio.com with the developer tools): a menu down the left -- the
//! account row at its head, then the pages under their group labels --
//! and the page beside it, its head over groups of rows in cards. Only the
//! pages this player has a counterpart for are here, in the reference's
//! order: the account; "Oynatıcı" under "Tercihler" (the subtitle, the
//! sound track, the player a source opens in); and "Oynatma" under "Bu
//! cihaz" (what the box's display and sound do with a film).
//!
//! It owns almost nothing. Each value on it belongs to whoever already kept
//! it, and the film's quick panel reaches the same owner, so a change in one
//! place is what the other shows:
//!
//! - the refresh: the control plane's display state (`content_matching`);
//! - the sound: the daemon's `audio.json`, changed with the same
//!   [`audio::player_choose`] the film's panel uses;
//! - the subtitle language and its timing: the daemon's `subtitles.json`;
//! - the account: the media core's provider block.
//!
//! What is left -- the player a source opens in, where a film left part-way
//! starts, how the subtitle this interface draws looks -- is this interface's
//! own and is kept in [`crate::prefs`].
//!
//! The remote: the places down the left, then the menu, then a page's
//! controls. Up and Down move inside the column the remote is in; Right or
//! Ok goes into the menu's page; Left and Back come back out one layer, and
//! from the menu they leave. Moving never changes a setting: on a control
//! only Ok does -- it turns a switch over, or opens the control's options
//! under it, where Up and Down move, Ok takes the one under the remote and
//! Back or Left closes the list unchanged.

use crate::pointer::Aim;
use mediabox_core::{AudioCodec, AudioDeviceChoice, AudioMode, AudioSetting, AudioStatus, OutputStatus};

use crate::prefs::{
    CaptionBackground, CaptionColor, CaptionEdge, CaptionPosition, CaptionSize, MediaPreferences, PlayerChoice,
    ResumeChoice,
};
use crate::screens::account::Session;
use crate::screens::audio;
use crate::screens::now_playing::{PREFERENCE_UNSET, PREFERRED_LANGUAGES, preference_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Account,
    Interface,
    /// "İçerik": the account's content settings and stream presets
    /// (`screens::content`), listed only for an account that has them.
    Content,
    Player,
    Playback,
    Shortcuts,
    Help,
}

/// The menu, top to bottom: the account row, then the reference's
/// "Tercihler", "Bu cihaz" and "Yardım" pages that have a counterpart here.
pub const CATEGORIES: [Category; 7] = [
    Category::Account,
    Category::Interface,
    Category::Content,
    Category::Player,
    Category::Playback,
    Category::Shortcuts,
    Category::Help,
];

impl Category {
    /// The page's title, and its name in the menu.
    pub fn label(self) -> &'static str {
        match self {
            Category::Account => "Hesap",
            Category::Interface => "Arayüz",
            Category::Content => "İçerik",
            Category::Player => "Oynatıcı",
            Category::Playback => "Oynatma",
            Category::Shortcuts => "Kısayollar",
            Category::Help => "Yardım ve hakkında",
        }
    }

    /// The menu item's mark, by its name in the reference's icon set
    /// (`useSettingsPages`: "movies-outline", "channels-outline", "keyboard",
    /// "help").
    pub fn icon(self) -> &'static str {
        match self {
            Category::Account => "",
            Category::Interface => "grid",
            Category::Content => "list",
            Category::Player => "movies-outline",
            Category::Playback => "channels-outline",
            Category::Shortcuts => "keyboard",
            Category::Help => "help",
        }
    }

    /// The menu group the page opens, upper-cased by the menu:
    /// SETTINGS_GROUP_PREFERENCES, SETTINGS_GROUP_THIS_DEVICE and
    /// SETTINGS_GROUP_HELP; empty for a page that continues the group above.
    pub fn group(self) -> &'static str {
        match self {
            Category::Account | Category::Content | Category::Player | Category::Help => "",
            Category::Interface => "Tercihler",
            Category::Playback => "Bu cihaz",
            Category::Shortcuts => "Yardım",
        }
    }

    /// The line under the page's title: SETTINGS_SCOPE_SAVED_ON_DEVICE for
    /// the reference's preference pages, nothing for the others.
    pub fn scope(self) -> &'static str {
        match self {
            Category::Interface | Category::Player => "Bu cihazda kaydedildi",
            // `syncedScope`: nothing for an account of one profile.
            Category::Account
            | Category::Content
            | Category::Playback
            | Category::Shortcuts
            | Category::Help => "",
        }
    }
}

/// Where each menu item's top is, in rem from the menu's top: the account
/// row (3.5rem), then each group 1.5rem under what is above it -- its label
/// (2rem) and its items (3.1rem) 0.15rem apart, as `.menu .group` lays them
/// out (measured: items 3.25rem apart, groups' labels 1.5rem under the last
/// item above).
pub fn menu_tops(categories: &[Category]) -> Vec<f32> {
    let mut tops = vec![0.0; categories.len()];
    let mut y = 3.5;
    for (at, category) in categories.iter().enumerate().skip(1) {
        if category.group().is_empty() {
            y += 0.15;
        } else {
            y += 1.5 + 2.0 + 0.15;
        }
        tops[at] = y;
        y += 3.1;
    }
    tops
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// The catalogue's places, down the left edge.
    Places,
    /// The settings menu.
    Categories,
    /// The controls of the page the menu is on.
    Controls,
}

/// Every control the screen has, and what changing it touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    DefaultPlayer,
    Resume,
    RefreshMatching,
    DisplaySync,
    AudioDevice,
    AudioMode,
    AudioFormat(AudioCodec),
    Transcode,
    AudioLanguage,
    SubtitleLanguage,
    AutoSync,
    ShowIncompatible,
    /// "Harici altyazı sağlayıcılar": OpenSubtitles.com off, without an
    /// account, or with one of the accounts added under Ayarlar > Hesaplar.
    SubtitleProviders,
    CaptionSize,
    CaptionColor,
    CaptionEdge,
    CaptionBackground,
    CaptionPosition,
    SignIn,
    SignOut,
    /// A row that only says something: a shortcut, a version, a licence.
    Static,
    Language,
    Zoom,
    Spotlight,
    SpotlightCatalogs,
    SpotlightPreview,
    SpotlightRows,
    HideSpoilers,
    Gamepad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// On or off; Ok turns it over.
    Toggle,
    /// One of several; Ok opens the list of them.
    Choice,
    /// Does something or goes somewhere.
    Action,
    /// A shortcut: its keys, drawn as the reference's `kbd`s.
    Keys,
    /// A reading: the label and, on the right, its value.
    Info,
    /// `Scale`: one of a few stops along a track; Left and Right move it.
    Scale,
    /// A value that opens a page of its own: the value and a chevron.
    Link,
    /// The spotlight's preview card, a row of its own across the card.
    Preview,
}

impl RowKind {
    pub fn name(self) -> &'static str {
        match self {
            RowKind::Toggle => "toggle",
            RowKind::Choice => "choice",
            RowKind::Action => "action",
            RowKind::Keys => "keys",
            RowKind::Info => "info",
            RowKind::Scale => "scale",
            RowKind::Link => "link",
            RowKind::Preview => "preview",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub control: Control,
    /// The heading of the group this row opens, empty when it continues one.
    pub group: String,
    pub label: String,
    /// The row's description line: only why it cannot be changed here.
    pub hint: String,
    pub kind: RowKind,
    pub value: String,
    pub on: bool,
    /// Every option, in the order the list shows them.
    pub choices: Vec<String>,
    pub selected: usize,
    pub enabled: bool,
    /// A colour's choice is drawn as the reference's colour input: the
    /// colour itself, ARGB.
    pub swatch: Option<u32>,
    /// A shortcut's combinations of keys, each read "veya" the next; the
    /// keys of one are pressed together.
    pub combos: Vec<Vec<String>>,
    /// The 1px line of the surface over the row (`.row + .row::before`):
    /// not over a card's first row, nor next to the preview card.
    pub rule: bool,
}

impl Row {
    fn new(control: Control, kind: RowKind, label: &str, hint: impl Into<String>) -> Self {
        Self {
            control,
            group: String::new(),
            label: label.into(),
            hint: hint.into(),
            kind,
            value: String::new(),
            on: false,
            choices: Vec::new(),
            selected: 0,
            enabled: true,
            swatch: None,
            combos: Vec::new(),
            rule: true,
        }
    }

    fn keys(label: &str, combos: &[&[&str]]) -> Self {
        Self {
            combos: combos.iter().map(|keys| keys.iter().map(|key| key.to_string()).collect()).collect(),
            ..Self::new(Control::Static, RowKind::Keys, label, "")
        }
    }

    fn info(label: &str, value: impl Into<String>) -> Self {
        Self { value: value.into(), ..Self::new(Control::Static, RowKind::Info, label, "") }
    }

    fn toggle(control: Control, label: &str, on: bool) -> Self {
        Self { on, ..Self::new(control, RowKind::Toggle, label, "") }
    }

    fn choice<T: Copy + PartialEq>(
        control: Control,
        label: &str,
        all: &[T],
        current: T,
        name: impl Fn(T) -> String,
    ) -> Self {
        let selected = all.iter().position(|value| *value == current).unwrap_or(0);
        Self {
            value: name(current),
            choices: all.iter().map(|value| name(*value)).collect(),
            selected,
            ..Self::new(control, RowKind::Choice, label, "")
        }
    }

    fn in_group(mut self, group: &str) -> Self {
        self.group = group.into();
        self
    }

    fn painted(mut self, argb: u32) -> Self {
        self.swatch = Some(argb);
        self
    }

    fn disabled(mut self, why: impl Into<String>) -> Self {
        self.enabled = false;
        self.hint = why.into();
        self
    }
}

/// What the rows are built from: the owners' last answers.
pub struct Context<'a> {
    pub prefs: &'a MediaPreferences,
    pub ui: &'a crate::prefs::InterfacePreferences,
    /// What "Günün Seçimi katalogları" says: the one catalogue's name, or
    /// how many there are (`SETTINGS_SPOTLIGHT_CATALOGS`).
    pub spotlight_value: String,
    /// Two catalogues or more: "Satırlarını panoda göster", else
    /// "Panodaki sırasını göster".
    pub spotlight_many: bool,
    pub audio: Option<&'a AudioStatus>,
    pub output: Option<&'a OutputStatus>,
    /// The daemon's subtitle preferences, as the film's panel keeps them.
    /// `auto_sync` is `None` until the daemon has said anything at all.
    pub subtitle_language: Option<&'a str>,
    /// Nothing chosen yet, which is not "Kapalı" (`NowPlaying::subtitle_unset`).
    pub subtitle_unset: bool,
    /// "Tercih edilen ses dili", as the daemon keeps it; `None` until it
    /// has said, which reads as its own default, English.
    pub audio_language: Option<&'a str>,
    pub subtitle_auto_sync: Option<bool>,
    pub subtitle_show_incompatible: Option<bool>,
    /// OpenSubtitles.com as the worker has it set up (`/media/opensubtitles`
    /// in the status): no key or password in it.
    pub opensubtitles: Option<&'a serde_json::Value>,
    pub session: &'a Session,
    /// Kodi is installed, as far as the launcher knows.
    pub kodi: bool,
}

pub fn rows(category: Category, ctx: &Context) -> Vec<Row> {
    let mut rows = match category {
        Category::Account => account_rows(ctx),
        Category::Interface => interface_rows(ctx),
        Category::Player => {
            let mut rows = subtitle_rows(ctx);
            rows.push(audio_language_row(ctx));
            rows.extend(player_rows(ctx));
            rows
        }
        Category::Playback => {
            let mut rows = video_rows(ctx);
            rows.extend(audio_rows(ctx));
            rows
        }
        Category::Shortcuts => shortcut_rows(),
        Category::Help => help_rows(),
        // Not rows: `screens::content` lays the page out.
        Category::Content => Vec::new(),
    };
    for at in 0..rows.len() {
        let previous = at.checked_sub(1).map(|before| rows[before].kind);
        rows[at].rule = at > 0
            && rows[at].group.is_empty()
            && rows[at].kind != RowKind::Preview
            && previous != Some(RowKind::Preview);
    }
    rows
}

/// The reference's "Arayüz" page (`routes/Settings/Interface`), in its
/// order: "Dil ve görüntü" -- the language and the zoom --, "Pano" -- the
/// spotlight's switch, its catalogues, its preview and its rows' switch --
/// and "Davranış". The spotlight's own rows are off (0.4, not reached)
/// while it is.
fn interface_rows(ctx: &Context) -> Vec<Row> {
    use crate::prefs::{INTERFACE_SCALES, LANGUAGES};
    let ui = ctx.ui;
    let language = LANGUAGES.iter().position(|(code, _)| *code == ui.language).unwrap_or(0);
    let scale = INTERFACE_SCALES.iter().position(|scale| *scale == ui.scale).unwrap_or(1);
    let off = !ui.spotlight.enabled;
    let dim = |mut row: Row| {
        if off {
            row.enabled = false;
        }
        row
    };
    vec![
        Row {
            value: LANGUAGES[language].1.into(),
            choices: LANGUAGES.iter().map(|(_, name)| name.to_string()).collect(),
            selected: language,
            ..Row::new(Control::Language, RowKind::Choice, "Kullanıcı Arayüzü Dili", "")
        }
        .in_group("Dil ve görüntü"),
        Row {
            choices: INTERFACE_SCALES.iter().map(|scale| format!("{scale} %")).collect(),
            selected: scale,
            ..Row::new(Control::Zoom, RowKind::Scale, "Arayüzü yakınlaştır", "")
        },
        Row::toggle(Control::Spotlight, "Günün Seçimini Göster", ui.spotlight.enabled).in_group("Pano"),
        dim(Row {
            value: ctx.spotlight_value.clone(),
            ..Row::new(Control::SpotlightCatalogs, RowKind::Link, "Günün Seçimi katalogları", "")
        }),
        dim(Row::new(Control::SpotlightPreview, RowKind::Preview, "", "")),
        dim(Row::toggle(
            Control::SpotlightRows,
            if ctx.spotlight_many { "Satırlarını panoda göster" } else { "Panodaki sırasını göster" },
            ui.spotlight.show_rows,
        )),
        Row::toggle(Control::HideSpoilers, "İzlenmemiş bölümlerin resmini bulanıklaştır", ui.hide_spoilers)
            .in_group("Davranış"),
        Row::toggle(Control::Gamepad, "Oyun kumandası desteğini etkinleştir", ui.gamepad),
    ]
}

/// The reference's "Kısayollar" page (`common/Shortcuts/shortcuts.json`),
/// for this box: its groups -- "Genel" and "Oynatıcı" -- and its way of
/// writing a shortcut, but the keys this interface answers, on the
/// television's remote and on a keyboard (`input::action_for_evdev`,
/// `input::action_for_key`, `actions::intent_for`).
fn shortcut_rows() -> Vec<Row> {
    vec![
        Row::keys("Gezin", &[&["↑"], &["↓"], &["←"], &["→"]]).in_group("Genel"),
        Row::keys("Seç", &[&["OK"], &["Enter"]]),
        Row::keys("Çık / Geri Dön", &[&["Geri"], &["Esc"], &["Backspace"]]),
        Row::keys("Ana Ekrana Dön", &[&["Ana Sayfa"], &["Home"]]),
        // `App::options`: the menu of "İzlemeye devam edin" and of the
        // library's titles, which a held Ok opens too.
        Row::keys("Seçenekleri Aç", &[&["Menü"], &["OK (basılı tut)"]]),
        Row::keys("Kapatma Menüsünü Aç", &[&["Güç"]]),
        Row::keys("Oynat / Duraklat", &[&["Oynat/Duraklat"], &["Boşluk"]]).in_group("Oynatıcı"),
        Row::keys("30 Saniye İleri Atlat", &[&["İleri Sar"]]),
        Row::keys("10 Saniye Geri Atlat", &[&["Geri Sar"]]),
        Row::keys("Sesi Ayarla", &[&["Ses +"], &["Ses −"]]),
        Row::keys("Sessize Almayı Aç/Kapat", &[&["Sessiz"]]),
        Row::keys("Altyazı ve Ses Ayarlarını Aç", &[&["Menü"]]),
        Row::keys("Durdur", &[&["Durdur"]]),
        Row::keys("Çık / Geri Dön", &[&["Geri"], &["Esc"]]),
    ]
}

/// The reference's "Yardım ve hakkında", with only what this box has: no
/// support desk, no pages on the web and no clipboard -- the version of
/// this interface and the build it was made from, and the notices of the
/// works it shows.
fn help_rows() -> Vec<Row> {
    vec![
        Row::info("Uygulama Sürümü", env!("CARGO_PKG_VERSION")).in_group("Filmler ve Diziler Hakkında"),
        Row::info("Yapım Sürümü", env!("MEDIABOX_TV_BUILD")),
        Row::info("Big Buck Bunny © 2008 Blender Foundation · CC BY 3.0", "").in_group("Yasal"),
        Row::info("Plus Jakarta Sans · SIL Open Font License 1.1", ""),
        Row::info("Stremio Icons · MIT", ""),
    ]
}

/// The reference's "Gelişmiş" group: where a source opens, and -- this
/// player's own -- where a film left part-way starts.
fn player_rows(ctx: &Context) -> Vec<Row> {
    let mut player = Row::choice(
        Control::DefaultPlayer,
        "Varsayılan oynatıcı",
        &PlayerChoice::ALL,
        ctx.prefs.player,
        |choice| choice.label().into(),
    );
    if !ctx.kodi {
        player = player.disabled("Kodi kurulu değil; filmler MediaBox'ta açılır");
    }
    vec![
        player.in_group("Gelişmiş"),
        Row::choice(Control::Resume, "Yarıda kalan film", &ResumeChoice::ALL, ctx.prefs.resume, |choice| {
            choice.label().into()
        }),
    ]
}

fn video_rows(ctx: &Context) -> Vec<Row> {
    let row = Row::toggle(
        Control::RefreshMatching,
        "Kare hızına göre yenileme",
        ctx.output.is_some_and(|output| output.content_matching),
    )
    .in_group("Görüntü");
    // Kodi's "Oynatımı görüntüye eşitle", a setting of its own beside the
    // refresh: it follows whatever refresh the display runs at.
    let sync = Row::toggle(
        Control::DisplaySync,
        "Oynatımı görüntüye eşitle",
        ctx.output.is_some_and(|output| output.display_sync),
    );
    match ctx.output {
        Some(_) => vec![row, sync],
        None => vec![
            row.disabled("Ekran durumu henüz okunmadı"),
            sync.disabled("Ekran durumu henüz okunmadı"),
        ],
    }
}

fn audio_rows(ctx: &Context) -> Vec<Row> {
    let Some(status) = ctx.audio else {
        return vec![
            Row::new(Control::AudioDevice, RowKind::Choice, "Ses çıkışı", "")
                .disabled("Ses durumu henüz okunmadı")
                .in_group("Ses"),
        ];
    };
    let setting = &status.setting;
    let plan = status.plan.clone().unwrap_or_else(|| mediabox_core::audio::plan(setting, &status.devices));
    let declared = audio::declared(status);

    let device = plan.device.as_ref();
    let mut choices = vec!["Otomatik".to_string()];
    choices.extend(status.devices.iter().map(|device| device.label.clone()));
    let mut rows = vec![
        Row {
            value: match (&setting.device, device) {
                (AudioDeviceChoice::Auto, Some(device)) => format!("Otomatik · {}", device.label),
                (AudioDeviceChoice::Auto, None) => "Otomatik".into(),
                (_, Some(device)) => device.label.clone(),
                (_, None) => "Yok".into(),
            },
            choices,
            selected: match &setting.device {
                AudioDeviceChoice::Auto => 0,
                AudioDeviceChoice::Device { id } => {
                    status.devices.iter().position(|device| &device.id == id).map_or(0, |at| at + 1)
                }
            },
            ..Row::new(Control::AudioDevice, RowKind::Choice, "Ses çıkışı", "")
        }
        .in_group("Ses"),
    ];

    let mode = Row::choice(Control::AudioMode, "Biçim", &AudioMode::ALL, setting.mode, |mode| mode.label().into());
    rows.push(if declared.is_empty() { mode.disabled("Bu cihaz yalnız PCM alır") } else { mode });

    for (at, codec) in declared.iter().enumerate() {
        let row = Row::toggle(Control::AudioFormat(*codec), codec.label(), plan.passthrough.contains(codec));
        rows.push(if at == 0 { row.in_group("Doğrudan geçen biçimler") } else { row });
    }

    let transcode =
        Row::toggle(Control::Transcode, "Dolby Digital dönüştürme", setting.ac3_transcode).in_group("Dönüştürme");
    rows.push(if declared.contains(&AudioCodec::Ac3) {
        transcode
    } else {
        transcode.disabled("Alıcı Dolby Digital bildirmiyor")
    });
    rows
}

/// The reference's "Ses" group on its player page, SETTINGS_DEFAULT_AUDIO_TRACK:
/// the daemon's "Tercih edilen ses dili", whatever the sound device is.
fn audio_language_row(ctx: &Context) -> Row {
    let current = ctx.audio_language.unwrap_or("en");
    Row {
        value: preference_name(Some(current)),
        choices: PREFERRED_LANGUAGES.iter().map(|code| preference_name(Some(code))).collect(),
        selected: PREFERRED_LANGUAGES.iter().position(|known| *known == current).unwrap_or(0),
        ..Row::new(Control::AudioLanguage, RowKind::Choice, "Varsayılan Ses İzi", "")
    }
    .in_group("Ses")
}

/// The reference's "Altyazılar" group, in its order -- language, size,
/// vertical position, colour, background, outline -- then this player's
/// own switches where the reference has its own.
fn subtitle_rows(ctx: &Context) -> Vec<Row> {
    let known = ctx.subtitle_auto_sync.is_some();
    let caption = &ctx.prefs.caption;
    let percent = |fraction: f32| format!("{}%", (fraction * 100.0).round() as i32);
    let mut language = Row {
        value: if ctx.subtitle_unset { PREFERENCE_UNSET.into() } else { preference_name(ctx.subtitle_language) },
        choices: std::iter::once(None)
            .chain(PREFERRED_LANGUAGES.iter().map(|code| Some(*code)))
            .map(preference_name)
            .collect(),
        // Past the last option while nothing is chosen: none carries the mark.
        selected: if ctx.subtitle_unset {
            PREFERRED_LANGUAGES.len() + 1
        } else {
            ctx.subtitle_language
                .and_then(|code| PREFERRED_LANGUAGES.iter().position(|known| *known == code))
                .map_or(0, |at| at + 1)
        },
        ..Row::new(Control::SubtitleLanguage, RowKind::Choice, "Varsayılan Altyazı Dili", "")
    }
    .in_group("Altyazılar");
    let mut auto_sync = Row::toggle(Control::AutoSync, "Otomatik eşitleme", ctx.subtitle_auto_sync.unwrap_or(true));
    let mut incompatible = Row::toggle(
        Control::ShowIncompatible,
        "AutoSync uyumsuz altyazıları göster",
        ctx.subtitle_show_incompatible.unwrap_or(false),
    );
    if !known {
        for row in [&mut language, &mut auto_sync, &mut incompatible] {
            row.enabled = false;
            row.hint = "Altyazı tercihleri okunuyor…".into();
        }
        language.value = "—".into();
    }
    vec![
        language,
        Row::choice(Control::CaptionSize, "Varsayılan Altyazı Boyutu", &CaptionSize::ALL, caption.size, |size| {
            percent(size.scale())
        }),
        Row::choice(Control::CaptionPosition, "Dikey Konum", &CaptionPosition::ALL, caption.position, |position| {
            percent(position.lift())
        }),
        Row::choice(Control::CaptionColor, "Altyazı rengi", &CaptionColor::ALL, caption.color, |color| {
            color.label().into()
        })
        .painted(0xff00_0000 | caption.color.rgb()),
        Row::choice(
            Control::CaptionBackground,
            "Altyazı arka plan rengi",
            &CaptionBackground::ALL,
            caption.background,
            |background| background.label().into(),
        )
        .painted(caption.background.argb()),
        Row::choice(Control::CaptionEdge, "Altyazı anahattı", &CaptionEdge::ALL, caption.edge, |edge| {
            edge.label().into()
        }),
        auto_sync,
        incompatible,
        providers_row(ctx.opensubtitles),
    ]
}

/// "Harici altyazı sağlayıcılar": OpenSubtitles.com off or on. Its key and
/// its account are set up under Ayarlar > Hesaplar, and this row cannot be
/// turned on before they are.
fn providers_row(setup: Option<&serde_json::Value>) -> Row {
    let read = |name: &str| setup.and_then(|v| v.get(name));
    let key_set = read("keySet").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let account = read("active").and_then(serde_json::Value::as_str).is_some();
    let on = read("enabled").and_then(serde_json::Value::as_bool).unwrap_or(true) && key_set && account;
    let choices = ["Kapalı", "OpenSubtitles.com"];
    let mut row = Row {
        value: choices[on as usize].into(),
        choices: choices.iter().map(|c| c.to_string()).collect(),
        selected: on as usize,
        ..Row::new(Control::SubtitleProviders, RowKind::Choice, "Harici altyazı sağlayıcılar", "")
    };
    if setup.is_none() {
        row.enabled = false;
        row.value = "—".into();
    } else if !key_set || !account {
        // Refused, and why: nothing to turn on before Hesaplar has it.
        row.enabled = false;
        row.value = "Kapalı · Ayarlar > Hesaplar".into();
    }
    row
}

/// The reference's account page has its identity card and the way out of
/// the account in it; a guest's has the way in.
fn account_rows(ctx: &Context) -> Vec<Row> {
    if ctx.session.authenticated {
        vec![Row::new(Control::SignOut, RowKind::Action, "Oturumu kapat", "")]
    } else {
        vec![Row::new(Control::SignIn, RowKind::Action, "Oturum aç", "")]
    }
}

// ----------------------------------------------------------------- the page
//
// Where everything on a page goes, in the reference's rem (1/128 of the
// panel's width), from the top of its pane: stremio-web's `Page`, `Group`,
// `Row` and their controls, as web.stremio.com computes them.

/// A page's head: the title (1.8rem at 1.3) and, with a scope, the gap of
/// 0.35rem and the scope line (0.95rem at 1.4); never less than 4rem.
pub fn head_height(scope: bool) -> f32 {
    let title = 1.8 * 1.3;
    if scope { (title + 0.35 + 0.95 * 1.4f32).max(4.0) } else { title.max(4.0) }
}

/// A group's margin above it, and its heading (min-height 2rem, 0.65rem
/// under it).
pub const GROUP_GAP: f32 = 2.0;
pub const HEADING: f32 = 2.0 + 0.65;
/// `.page-container`: at most 46rem wide.
pub const PAGE_WIDTH: f32 = 46.0;
/// Where the page starts: the 6rem bar, the 19rem menu, and `.pane`'s 3rem
/// padding on its left.
pub const PAGE_X: f32 = 28.0;

/// The page's width on a panel `view_w` rem wide: `.pane` is the width the
/// menu leaves (`flex: 1`), less its 3rem padding each side, and the page
/// all of it (`width: 100%`) up to 46rem.
pub fn page_width(view_w: f32) -> f32 {
    (view_w - PAGE_X - 3.0).clamp(1.0, PAGE_WIDTH)
}

/// Whether the scale's row is stacked (`stackOnPhone`'s `.row.stack`: the
/// label over the scale, the scale the row's width): where the 19rem scale
/// would leave its label under 8rem of the row's width, less the row's
/// 1.25rem sides and the 1.5rem between the two. Stremio lays its pages out
/// full width before that would happen; the menu here keeps its place.
pub fn scale_stacked(page_w: f32) -> bool {
    page_w - 2.5 - 1.5 - 19.0 < 8.0
}

/// The subtitle preview over the first card of the player page: 16:9 of
/// the page's width.
pub fn preview(page_w: f32) -> f32 {
    page_w * 9.0 / 16.0
}
/// The account's identity card: 1.25rem round a 5rem picture.
pub const IDENTITY: f32 = 5.0 + 2.0 * 1.25;
/// The spotlight's preview card (`PreviewCard`): 16:6.4 of the card's width
/// less 1.25rem each side.
pub fn preview_card(page_w: f32) -> f32 {
    (page_w - 2.5) * 6.4 / 16.0
}

/// A row's height: 0.75rem above and below the taller of its text and its
/// control, never under 4.25rem. A description adds 0.15rem and a line of
/// 0.875rem at 1.45 under the label (1rem at 1.4).
pub fn row_height(row: &Row, page_w: f32) -> f32 {
    if row.kind == RowKind::Scale && scale_stacked(page_w) {
        // `.row.stack`: the label (1.4rem), 0.75rem, and the scale under it.
        return 1.5 + 1.4 + 0.75 + (1.0 + 0.5 + 1.7);
    }
    match row.kind {
        // `.row.keys`: 0.6rem above and 0.9rem under the 2.5rem keys,
        // never under 3.75rem.
        RowKind::Keys => return (1.5f32 + 2.5).max(3.75),
        // `.row.thin`: 0.4rem above and below, never under 3.25rem.
        RowKind::Info => return (0.8f32 + 1.4).max(3.25),
        // `.preview`: 16:6.4 of the card less its 1.25rem sides, and
        // 0.75rem under it.
        RowKind::Preview => return preview_card(page_w) + 0.75,
        _ => {}
    }
    let text: f32 = 1.4 + if row.hint.is_empty() { 0.0 } else { 0.15 + 0.875 * 1.45 };
    let control = match (row.kind, row.swatch) {
        // The colour input: 1.3rem above and below, and 2px of border each
        // side (2px is 2/15 of a rem on the 1920 design).
        (RowKind::Choice, Some(_)) => 2.6 + 4.0 / 15.0,
        // The select: 3rem.
        (RowKind::Choice, None) => 3.0,
        (RowKind::Toggle, _) => 1.7,
        (RowKind::Action, _) => 2.75,
        // `Scale`: each stop's label (0.8rem, a line of 1rem measured) over
        // the 1.7rem track and 0.5rem between.
        (RowKind::Scale, _) => 1.0 + 0.5 + 1.7,
        // `.value` of the spotlight's catalogues: 3rem.
        (RowKind::Link, _) => 3.0,
        (RowKind::Keys | RowKind::Info | RowKind::Preview, _) => 0.0,
    };
    (1.5 + text.max(control)).max(4.25)
}

/// Where a row sits on its page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    /// The row's top, from the top of the page.
    pub y: f32,
    pub h: f32,
    /// On a row that opens a card: the card's height, from its top -- the
    /// preview's top on the first card of the player page.
    pub card: f32,
}

/// Every row of `category`'s page, placed on a page `page_w` rem wide
/// ([`page_width`]); and the page's height.
pub fn place(category: Category, rows: &[Row], page_w: f32) -> (Vec<Placed>, f32) {
    let mut y = head_height(!category.scope().is_empty());
    if category == Category::Account {
        y += GROUP_GAP;
        let placed = rows.iter().map(|_| Placed { y, h: IDENTITY, card: IDENTITY }).collect();
        return (placed, y + IDENTITY + 5.0);
    }
    let mut placed: Vec<Placed> = Vec::with_capacity(rows.len());
    let mut opened = 0;
    for (at, row) in rows.iter().enumerate() {
        if !row.group.is_empty() || at == 0 {
            y += GROUP_GAP + HEADING;
            opened = at;
            if category == Category::Player && at == 0 {
                y += preview(page_w);
            }
        }
        let h = row_height(row, page_w);
        placed.push(Placed { y, h, card: 0.0 });
        y += h;
        let top = placed[opened].y - if category == Category::Player && opened == 0 { preview(page_w) } else { 0.0 };
        placed[opened].card = y - top;
    }
    // The pane's padding under the last card.
    (placed, y + 5.0)
}

// ------------------------------------------------------------------ the focus

pub struct MediaSettings {
    pub zone: Zone,
    pub category: usize,
    /// On the places column: the one the remote is on.
    pub place: usize,
    /// Each category's own row, so leaving one and coming back lands where
    /// it was: by the category's place in `CATEGORIES`.
    rows: [usize; CATEGORIES.len()],
    /// A control's options, open over it.
    pub picker: Option<Picker>,
    /// Whether the menu lists "İçerik": the account can arrange its content
    /// or keeps stream presets (`useSettingsPages`).
    pub content: bool,
}

/// What a pointer is over on this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsTarget {
    Place(usize),
    Category(usize),
    Control(usize),
    Option(usize),
}

/// The options of one control, open: which control, and the option the
/// remote is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picker {
    pub control: Control,
    pub focus: usize,
}

/// How many options a list shows at once; a longer one scrolls.
pub const PICKER_VISIBLE: usize = 7;

/// The first option drawn of `total` with the remote on `focus`: the focus
/// stays in view with one more below it while there is one.
pub fn picker_first(total: usize, focus: usize) -> usize {
    if total <= PICKER_VISIBLE {
        return 0;
    }
    (focus + 2).saturating_sub(PICKER_VISIBLE).min(total - PICKER_VISIBLE)
}

/// The place this screen is, in the catalogue's column of places.
pub const HERE: usize = 3;
const PLACES: usize = 4;

/// What a press asks of the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Moved,
    Unchanged,
    /// Turn this switch over, or do this action.
    Change(Control),
    /// Set this control to its option at this index.
    Pick(Control, usize),
    /// Go to this place of the catalogue.
    Place(usize),
}

impl MediaSettings {
    pub fn new() -> Self {
        // The reference opens its settings on the first of its preferences.
        Self {
            zone: Zone::Categories,
            category: 1,
            place: HERE,
            rows: [0; CATEGORIES.len()],
            picker: None,
            content: false,
        }
    }

    /// The menu's pages, in its order: "İçerik" only where the account has it.
    pub fn categories(&self) -> Vec<Category> {
        CATEGORIES
            .into_iter()
            .filter(|category| *category != Category::Content || self.content)
            .collect()
    }

    pub fn current(&self) -> Category {
        let categories = self.categories();
        categories[self.category.min(categories.len() - 1)]
    }

    /// The current page's place in `CATEGORIES`, where its row is kept.
    fn slot(&self) -> usize {
        let current = self.current();
        CATEGORIES
            .iter()
            .position(|category| *category == current)
            .unwrap_or(0)
    }

    pub fn row(&self) -> usize {
        self.rows[self.slot()]
    }

    /// "İçerik" listed or not, as the account turns out to have it: the
    /// menu stays on the page it is on, or -- that page gone -- on the one
    /// before it.
    pub fn set_content(&mut self, available: bool) {
        if self.content == available {
            return;
        }
        let current = self.current();
        self.content = available;
        let categories = self.categories();
        self.category = match categories.iter().position(|category| *category == current) {
            Some(at) => at,
            None => {
                if self.zone == Zone::Controls {
                    self.zone = Zone::Categories;
                }
                categories
                    .iter()
                    .position(|category| *category == Category::Interface)
                    .unwrap_or(0)
            }
        };
    }

    /// Into the page's own controls, for a page that lays them out itself.
    pub fn enter_page(&mut self) {
        self.zone = Zone::Controls;
    }

    /// Opened from the catalogue: on the menu, on the page it was last
    /// on.
    pub fn enter(&mut self) {
        self.zone = Zone::Categories;
        self.place = HERE;
        self.picker = None;
    }

    /// Back on this screen from one it opened (the sign-in form): where it
    /// was, unless that was the places.
    pub fn arrive(&mut self) {
        if self.zone == Zone::Places {
            self.zone = Zone::Categories;
            self.place = HERE;
        }
    }

    /// The controls changed under the remote -- a device went, the account
    /// signed out: it stays on a row that is there and can be changed, or
    /// goes back to the menu.
    pub fn settle(&mut self, rows: &[Row]) {
        self.category = self.category.min(self.categories().len() - 1);
        let at = self.slot();
        if rows.is_empty() {
            self.rows[at] = 0;
        } else {
            self.rows[at] = self.rows[at].min(rows.len() - 1);
        }
        // A list stays open only over the control it belongs to, while that
        // control can still be changed.
        if let Some(picker) = self.picker {
            match rows.get(self.rows[at]) {
                Some(row) if row.enabled && row.control == picker.control && !row.choices.is_empty() => {
                    let focus = picker.focus.min(row.choices.len() - 1);
                    self.picker = Some(Picker { focus, ..picker });
                }
                _ => self.picker = None,
            }
        }
        // "İçerik" has no rows: its page keeps its own focus.
        if self.zone == Zone::Controls
            && self.current() != Category::Content
            && !rows.get(self.rows[at]).is_some_and(|row| row.enabled)
        {
            match nearest_enabled(rows, self.rows[at]) {
                Some(row) => self.rows[at] = row,
                None => self.zone = Zone::Categories,
            }
        }
    }

    /// The remote onto what a pointer is over: a place, a category, a
    /// control that can be changed, or -- only while a list is open -- one
    /// of its options. `rows` are the controls of the category the remote is
    /// on.
    pub fn point(&mut self, target: MsTarget, rows: &[Row]) -> Aim {
        let held = self.rows[self.slot()];
        if let Some(picker) = self.picker.as_mut() {
            let total = rows
                .get(held)
                .map_or(0, |row| row.choices.len());
            return match target {
                MsTarget::Option(at) => Aim::set(&mut picker.focus, at, at < total),
                _ => Aim::Refused,
            };
        }
        let before = (
            self.zone,
            self.place,
            self.category,
            self.rows[self.slot()],
        );
        match target {
            MsTarget::Place(at) if at < PLACES => {
                self.zone = Zone::Places;
                self.place = at;
            }
            MsTarget::Category(at) if at < self.categories().len() => {
                self.zone = Zone::Categories;
                self.category = at;
            }
            MsTarget::Control(at) if rows.get(at).is_some_and(|row| row.enabled) => {
                self.zone = Zone::Controls;
                self.rows[self.slot()] = at;
            }
            _ => return Aim::Refused,
        }
        if before
            == (
                self.zone,
                self.place,
                self.category,
                self.rows[self.slot()],
            )
        {
            Aim::Here
        } else {
            Aim::Moved
        }
    }

    /// A control's list is open over the page.
    pub fn modal(&self) -> bool {
        self.picker.is_some()
    }

    /// `rows` are the controls of the category the remote is on.
    pub fn step(&mut self, dx: i32, dy: i32, rows: &[Row]) -> Step {
        let held = self.rows[self.slot()];
        if let Some(picker) = self.picker.as_mut() {
            // Left is out of the list, unchanged; Right means nothing in it.
            if dx < 0 {
                self.picker = None;
                return Step::Moved;
            }
            if dy == 0 {
                return Step::Unchanged;
            }
            let total = rows.get(held).map_or(0, |row| row.choices.len());
            let next = (picker.focus as i32 + dy.signum()).clamp(0, total.saturating_sub(1) as i32) as usize;
            if next == picker.focus {
                return Step::Unchanged;
            }
            picker.focus = next;
            return Step::Moved;
        }
        match self.zone {
            Zone::Places => {
                if dx > 0 {
                    self.zone = Zone::Categories;
                    self.place = HERE;
                    return Step::Moved;
                }
                if dy != 0 {
                    let next = (self.place as i32 + dy.signum()).clamp(0, PLACES as i32 - 1) as usize;
                    let moved = next != self.place;
                    self.place = next;
                    return if moved { Step::Moved } else { Step::Unchanged };
                }
                Step::Unchanged
            }
            Zone::Categories => {
                if dx > 0 {
                    return self.enter_controls(rows);
                }
                if dx < 0 {
                    self.zone = Zone::Places;
                    self.place = HERE;
                    return Step::Moved;
                }
                if dy != 0 {
                    let last = self.categories().len() as i32 - 1;
                    let next = (self.category as i32 + dy.signum()).clamp(0, last) as usize;
                    let moved = next != self.category;
                    self.category = next;
                    return if moved { Step::Moved } else { Step::Unchanged };
                }
                Step::Unchanged
            }
            Zone::Controls => {
                // `Scale`: Left and Right move the stop and keep it at once,
                // as its arrow keys do; off its first stop Left is out.
                if dx != 0 {
                    if let Some(row) = rows.get(self.row()).filter(|row| row.kind == RowKind::Scale) {
                        let next = row.selected as i32 + dx.signum();
                        if next >= 0 && (next as usize) < row.choices.len() {
                            return Step::Pick(row.control, next as usize);
                        }
                        if dx > 0 {
                            return Step::Unchanged;
                        }
                    }
                }
                if dx < 0 {
                    self.zone = Zone::Categories;
                    return Step::Moved;
                }
                // Right changes nothing: a setting is changed with Ok.
                if dx > 0 {
                    return Step::Unchanged;
                }
                if dy != 0 {
                    let at = self.slot();
                    let mut next = self.rows[at] as i32;
                    loop {
                        next += dy.signum();
                        if next < 0 || next >= rows.len() as i32 {
                            return Step::Unchanged;
                        }
                        if rows[next as usize].enabled {
                            break;
                        }
                    }
                    self.rows[at] = next as usize;
                    return Step::Moved;
                }
                Step::Unchanged
            }
        }
    }

    /// Ok.
    pub fn select(&mut self, rows: &[Row]) -> Step {
        if let Some(picker) = self.picker.take() {
            return Step::Pick(picker.control, picker.focus);
        }
        match self.zone {
            Zone::Places => Step::Place(self.place),
            Zone::Categories => self.enter_controls(rows),
            Zone::Controls => self.change(rows),
        }
    }

    /// Back: an open list closes unchanged; the controls go back to the
    /// menu. False on the menu or the places, which is the screen's way out.
    pub fn back(&mut self) -> bool {
        if self.picker.take().is_some() {
            return true;
        }
        match self.zone {
            Zone::Controls => {
                self.zone = Zone::Categories;
                true
            }
            Zone::Categories | Zone::Places => false,
        }
    }

    fn enter_controls(&mut self, rows: &[Row]) -> Step {
        let at = self.slot();
        let remembered = self.rows[at].min(rows.len().saturating_sub(1));
        let Some(row) = nearest_enabled(rows, remembered) else {
            return Step::Unchanged;
        };
        self.rows[at] = row;
        self.zone = Zone::Controls;
        Step::Moved
    }

    /// Ok on a control: a switch turns over, an action is done, and a
    /// choice opens its list on the option in force.
    fn change(&mut self, rows: &[Row]) -> Step {
        match rows.get(self.row()) {
            Some(row) if row.enabled && row.kind == RowKind::Choice && !row.choices.is_empty() => {
                let focus = if row.selected < row.choices.len() { row.selected } else { 0 };
                self.picker = Some(Picker { control: row.control, focus });
                Step::Moved
            }
            Some(row) if row.enabled && matches!(row.kind, RowKind::Toggle | RowKind::Action | RowKind::Link | RowKind::Preview) => {
                Step::Change(row.control)
            }
            _ => Step::Unchanged,
        }
    }

    /// The subtitle's look while a list of it is open: the option under the
    /// remote, so the preview shows it before it is taken. What is kept
    /// otherwise.
    pub fn caption_preview(&self, prefs: &MediaPreferences) -> crate::prefs::CaptionStyle {
        self.picker
            .and_then(|picker| prefs_pick(prefs, picker.control, picker.focus))
            .map_or(prefs.caption, |candidate| candidate.caption)
    }
}

/// The enabled row at `from`, or the nearest one after it, or before it.
fn nearest_enabled(rows: &[Row], from: usize) -> Option<usize> {
    (from..rows.len()).chain((0..from.min(rows.len())).rev()).find(|at| rows[*at].enabled)
}

// ---------------------------------------------------------------- the changes

/// The sound setting a switch about sound sends when turned over, the way
/// the film's panel sends it, or `None` for a control that is not one.
pub fn audio_toggle(status: &AudioStatus, control: Control) -> Option<AudioSetting> {
    Some(match control {
        Control::AudioFormat(codec) => audio::player_choose(status, audio::PlayerAct::Format(codec)),
        Control::Transcode => audio::player_choose(status, audio::PlayerAct::Transcode),
        _ => return None,
    })
}

/// The sound setting choosing option `index` of a sound list sends, or
/// `None` for a control that is not one, or an option that is not there.
pub fn audio_pick(status: &AudioStatus, control: Control, index: usize) -> Option<AudioSetting> {
    let setting = &status.setting;
    Some(match control {
        Control::AudioDevice => AudioSetting {
            device: match index {
                0 => AudioDeviceChoice::Auto,
                n => AudioDeviceChoice::Device { id: status.devices.get(n - 1)?.id.clone() },
            },
            ..setting.clone()
        },
        Control::AudioMode => audio::with_mode(setting, *AudioMode::ALL.get(index)?),
        _ => return None,
    })
}

/// The subtitle language option `index` of its list stands for: `None` is
/// "Kapalı".
pub fn language_pick(index: usize) -> Option<String> {
    index.checked_sub(1).and_then(|at| PREFERRED_LANGUAGES.get(at)).map(|code| code.to_string())
}

/// `prefs` with `control` set to its option `index`, or `None` for a
/// control kept elsewhere or an option that is not there.
pub fn prefs_pick(prefs: &MediaPreferences, control: Control, index: usize) -> Option<MediaPreferences> {
    let mut prefs = *prefs;
    let caption = &mut prefs.caption;
    match control {
        Control::DefaultPlayer => prefs.player = *PlayerChoice::ALL.get(index)?,
        Control::Resume => prefs.resume = *ResumeChoice::ALL.get(index)?,
        Control::CaptionSize => caption.size = *CaptionSize::ALL.get(index)?,
        Control::CaptionColor => caption.color = *CaptionColor::ALL.get(index)?,
        Control::CaptionEdge => caption.edge = *CaptionEdge::ALL.get(index)?,
        Control::CaptionBackground => caption.background = *CaptionBackground::ALL.get(index)?,
        Control::CaptionPosition => caption.position = *CaptionPosition::ALL.get(index)?,
        _ => return None,
    }
    Some(prefs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(signed: bool) -> Session {
        Session { authenticated: signed, email: if signed { "a@b.c".into() } else { String::new() }, addons: Some(3), avatar: None }
    }

    fn ctx<'a>(prefs: &'a MediaPreferences, session: &'a Session) -> Context<'a> {
        static UI: std::sync::OnceLock<crate::prefs::InterfacePreferences> = std::sync::OnceLock::new();
        Context {
            prefs,
            ui: UI.get_or_init(crate::prefs::InterfacePreferences::default),
            spotlight_value: String::new(),
            spotlight_many: true,
            audio: None,
            output: None,
            subtitle_language: None,
            subtitle_unset: false,
            audio_language: None,
            subtitle_auto_sync: None,
            subtitle_show_incompatible: None,
            opensubtitles: None,
            session,
            kodi: true,
        }
    }

    fn controls(rows: &[Row]) -> Vec<Control> {
        rows.iter().map(|row| row.control).collect()
    }

    /// The contract the remote is held to: up and down inside a column,
    /// right or Ok into the path's category, left and Back out one layer.
    /// A pointer on a category, a control that can be changed or a place is
    /// the remote on it; a control that cannot be changed refuses it; an
    /// open list is all it reaches.
    /// Back: an open list closes unchanged, the controls go back to the
    /// path, and from the path it is the application's (out to the board).
    #[test]
    fn back_from_the_catalogue_s_settings_goes_up_one_level_at_a_time() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let rows = rows(Category::Player, &ctx(&prefs, &session));
        let mut screen = MediaSettings::new();
        screen.enter();
        let with_choices = rows
            .iter()
            .position(|row| row.enabled && !row.choices.is_empty())
            .expect("a list");
        screen.point(MsTarget::Control(with_choices), &rows);
        screen.picker = Some(Picker {
            control: rows[with_choices].control,
            focus: 0,
        });
        assert!(screen.back(), "the list closes");
        assert!(!screen.modal());
        assert_eq!(screen.zone, Zone::Controls);
        assert!(screen.back(), "the controls to the path");
        assert_eq!(screen.zone, Zone::Categories);
        assert!(!screen.back(), "out is the application's");
    }

    #[test]
    fn a_pointer_walks_the_catalogue_s_settings() {
        use crate::pointer::Aim;
        let prefs = MediaPreferences::default();
        let session = session(false);
        let rows = rows(Category::Player, &ctx(&prefs, &session));
        let mut screen = MediaSettings::new();
        screen.enter();
        assert_eq!(screen.point(MsTarget::Category(1), &rows), Aim::Here);
        assert_eq!(screen.point(MsTarget::Control(1), &rows), Aim::Moved);
        assert_eq!((screen.zone, screen.row()), (Zone::Controls, 1));
        assert_eq!(
            screen.point(MsTarget::Control(rows.len()), &rows),
            Aim::Refused
        );
        assert_eq!(screen.point(MsTarget::Place(0), &rows), Aim::Moved);
        assert_eq!(screen.zone, Zone::Places);
        assert_eq!(screen.point(MsTarget::Place(PLACES), &rows), Aim::Refused);
        assert_eq!(
            screen.point(MsTarget::Option(0), &rows),
            Aim::Refused,
            "no list open"
        );
        // A list open over a control.
        let with_choices = rows
            .iter()
            .position(|row| row.enabled && !row.choices.is_empty())
            .expect("a list");
        screen.point(MsTarget::Control(with_choices), &rows);
        screen.picker = Some(Picker {
            control: rows[with_choices].control,
            focus: 0,
        });
        assert!(screen.modal());
        assert_eq!(
            screen.point(MsTarget::Category(2), &rows),
            Aim::Refused,
            "under the list"
        );
        assert_eq!(screen.point(MsTarget::Option(1), &rows), Aim::Moved);
        assert_eq!(screen.point(MsTarget::Option(99), &rows), Aim::Refused);
    }

    #[test]
    fn the_remote_goes_in_and_out_one_column_at_a_time() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        context.subtitle_auto_sync = Some(true);
        let rows = rows(Category::Player, &context);
        let mut screen = MediaSettings::new();
        screen.enter();
        assert_eq!(screen.zone, Zone::Categories);
        assert_eq!(screen.step(1, 0, &rows), Step::Moved);
        assert_eq!(screen.zone, Zone::Controls);
        assert_eq!(screen.row(), 0);
        // "Harici altyazı sağlayıcılar" is closed with no setup read, and
        // stepped over.
        for _ in 1..rows.iter().filter(|row| row.enabled).count() {
            assert_eq!(screen.step(0, 1, &rows), Step::Moved);
        }
        assert_eq!(screen.step(0, 1, &rows), Step::Unchanged, "the last row");
        assert_eq!(screen.step(-1, 0, &rows), Step::Moved);
        assert_eq!(screen.zone, Zone::Categories);
        assert_eq!(screen.step(-1, 0, &rows), Step::Moved);
        assert_eq!(screen.zone, Zone::Places);
        assert_eq!(screen.place, HERE, "on the place this screen is");
        assert_eq!(screen.step(0, -1, &rows), Step::Moved);
        assert_eq!(screen.select(&rows), Step::Place(2));
        assert_eq!(screen.step(1, 0, &rows), Step::Moved);
        assert_eq!(screen.zone, Zone::Categories);
        // Back: the controls to the path, and from the path away.
        screen.select(&rows);
        assert_eq!(screen.zone, Zone::Controls);
        assert!(screen.back());
        assert_eq!(screen.zone, Zone::Categories);
        assert!(!screen.back());
    }

    /// Moving never changes a setting, on the keyboard or the remote: only
    /// Ok does. A choice opens its list on the option in force, every option
    /// in it; Up and Down move in it, Ok takes one, Back and Left close it
    /// with nothing changed.
    #[test]
    fn only_ok_changes_a_setting_and_a_choice_shows_every_option() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        context.subtitle_language = Some("tr");
        context.subtitle_auto_sync = Some(true);
        context.subtitle_show_incompatible = Some(false);
        let rows = rows(Category::Player, &context);
        let mut screen = MediaSettings::new();
        screen.select(&rows);
        assert_eq!(rows[screen.row()].control, Control::SubtitleLanguage);
        // Left and right, on every row: nothing is changed.
        for _ in 0..rows.len() {
            assert!(!matches!(screen.step(1, 0, &rows), Step::Change(_) | Step::Pick(..)));
            screen.step(0, 1, &rows);
        }
        while screen.row() > 0 {
            screen.step(0, -1, &rows);
        }
        // Ok on the language: its list, on Türkçe, "Kapalı" first.
        assert_eq!(rows[0].choices.len(), 1 + PREFERRED_LANGUAGES.len());
        assert_eq!(rows[0].choices[0], "Kapalı");
        assert_eq!(screen.select(&rows), Step::Moved);
        assert_eq!(screen.picker, Some(Picker { control: Control::SubtitleLanguage, focus: 1 }));
        assert_eq!(screen.step(1, 0, &rows), Step::Unchanged, "right means nothing in the list");
        assert_eq!(screen.step(0, 1, &rows), Step::Moved);
        assert_eq!(screen.select(&rows), Step::Pick(Control::SubtitleLanguage, 2));
        assert_eq!(language_pick(2).as_deref(), Some("en"));
        assert_eq!(language_pick(0), None, "Kapalı");
        assert_eq!(screen.picker, None);
        // Back closes a list unchanged, and stays on the row.
        screen.select(&rows);
        screen.step(0, 1, &rows);
        assert!(screen.back());
        assert_eq!((screen.picker, screen.zone), (None, Zone::Controls));
        // Left closes it too.
        screen.select(&rows);
        assert_eq!(screen.step(-1, 0, &rows), Step::Moved);
        assert_eq!((screen.picker, screen.zone), (None, Zone::Controls));
        // A switch turns over on Ok, and has no list.
        while rows[screen.row()].control != Control::AutoSync {
            screen.step(0, 1, &rows);
        }
        assert_eq!(screen.select(&rows), Step::Change(Control::AutoSync));
        assert_eq!(screen.picker, None);
    }

    /// The preview shows the option under the remote while a list of the
    /// subtitle's look is open; nothing is kept until Ok.
    #[test]
    fn the_preview_follows_the_list_before_anything_is_kept() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let rows = rows(Category::Player, &ctx(&prefs, &session));
        let mut screen = MediaSettings::new();
        screen.select(&rows);
        assert_eq!(rows[screen.row()].control, Control::CaptionSize);
        assert_eq!(screen.caption_preview(&prefs), prefs.caption);
        screen.select(&rows);
        screen.step(0, 1, &rows);
        assert_eq!(screen.caption_preview(&prefs).size, CaptionSize::Large);
        assert_eq!(prefs.caption.size, CaptionSize::Normal, "kept only on Ok");
        screen.back();
        assert_eq!(screen.caption_preview(&prefs), prefs.caption);
        let picked = prefs_pick(&prefs, Control::CaptionSize, 2).unwrap();
        assert_eq!(picked.caption.size, CaptionSize::Large);
        assert!(prefs_pick(&prefs, Control::CaptionSize, 9).is_none(), "no such option");
    }

    #[test]
    fn a_long_list_scrolls_with_the_remote() {
        assert_eq!(picker_first(3, 2), 0);
        assert_eq!(picker_first(18, 0), 0);
        assert_eq!(picker_first(18, 6), 1);
        assert_eq!(picker_first(18, 17), 11);
    }

    #[test]
    fn each_category_remembers_its_row() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let context = ctx(&prefs, &session);
        let mut screen = MediaSettings::new();
        let subtitles = rows(Category::Player, &context);
        // The reference opens on its first preference, "Arayüz".
        assert_eq!(screen.current(), Category::Interface);
        screen.step(0, 1, &[]);
        assert_eq!(screen.current(), Category::Player);
        // The daemon has not answered: the language cannot be reached, and
        // the remote lands on the first row that can.
        assert_eq!(screen.select(&subtitles), Step::Moved);
        assert_eq!(subtitles[screen.row()].control, Control::CaptionSize);
        screen.step(0, 1, &subtitles);
        screen.step(0, 1, &subtitles);
        assert_eq!(subtitles[screen.row()].control, Control::CaptionColor);
        assert_eq!(screen.step(0, -1, &subtitles), Step::Moved);
        assert_eq!(screen.step(0, -1, &subtitles), Step::Moved);
        assert_eq!(screen.step(0, -1, &subtitles), Step::Unchanged, "the unread row is stepped over");
        screen.step(0, 1, &subtitles);
        screen.back();
        screen.step(0, 1, &[]);
        screen.step(0, -1, &[]);
        screen.select(&subtitles);
        assert_eq!(subtitles[screen.row()].control, Control::CaptionPosition);
    }

    #[test]
    fn the_path_never_steps_off_its_ends() {
        let mut screen = MediaSettings::new();
        for _ in 0..10 {
            screen.step(0, 1, &[]);
        }
        assert_eq!(screen.current(), Category::Help);
        for _ in 0..10 {
            screen.step(0, -1, &[]);
        }
        assert_eq!(screen.current(), Category::Account);
        // Nothing to go into is staying on the path.
        assert_eq!(screen.select(&[]), Step::Unchanged);
        assert_eq!(screen.zone, Zone::Categories);
    }

    #[test]
    fn a_row_that_goes_away_takes_the_remote_somewhere_that_is_there() {
        let prefs = MediaPreferences::default();
        let signed = session(true);
        let rows = rows(Category::Account, &ctx(&prefs, &signed));
        assert_eq!(controls(&rows), [Control::SignOut]);
        let mut screen = MediaSettings::new();
        screen.category = 0;
        screen.select(&rows);
        assert_eq!(screen.select(&rows), Step::Change(Control::SignOut));
        let out = session(false);
        let rows = super::rows(Category::Account, &ctx(&prefs, &out));
        screen.settle(&rows);
        assert_eq!(screen.select(&rows), Step::Change(Control::SignIn));
    }

    #[test]
    fn a_player_choice_steps_round_and_kodi_absent_is_said() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        let player = |rows: Vec<Row>| rows.into_iter().find(|row| row.control == Control::DefaultPlayer).unwrap();
        let row = player(rows(Category::Player, &context));
        assert_eq!(row.group, "Gelişmiş");
        assert_eq!(row.choices, ["MediaBox", "Kodi", "Sor"]);
        assert_eq!(row.selected, 0);
        let next = prefs_pick(&prefs, Control::DefaultPlayer, 1).unwrap();
        assert_eq!(next.player, PlayerChoice::Kodi);
        assert!(prefs_pick(&prefs, Control::RefreshMatching, 0).is_none(), "kept by the display, not here");
        context.kodi = false;
        let row = player(super::rows(Category::Player, &context));
        assert!(!row.enabled);
        assert!(row.hint.contains("Kodi"));
    }

    /// Nothing chosen yet: said so, no option marked, and the list opens on
    /// "Kapalı", which Ok then chooses.
    #[test]
    fn an_unset_subtitle_language_marks_no_option() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        context.subtitle_auto_sync = Some(true);
        let off = rows(Category::Player, &context);
        assert_eq!((off[0].value.as_str(), off[0].selected), ("Kapalı", 0));
        context.subtitle_unset = true;
        let unset = rows(Category::Player, &context);
        assert_eq!(unset[0].value, "Belirtilmedi");
        assert!(unset[0].selected >= unset[0].choices.len());
        let mut screen = MediaSettings::new();
        assert_eq!(screen.change(&unset[..1]), Step::Moved);
        assert_eq!(screen.picker.map(|picker| picker.focus), Some(0));
        assert_eq!(language_pick(0), None);
    }

    #[test]
    fn the_subtitle_rows_are_the_references_and_say_what_the_daemon_keeps() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        context.subtitle_language = Some("tr");
        context.subtitle_auto_sync = Some(false);
        context.subtitle_show_incompatible = Some(true);
        let rows = rows(Category::Player, &context);
        assert_eq!(
            rows.iter().take(8).map(|row| row.label.as_str()).collect::<Vec<_>>(),
            [
                "Varsayılan Altyazı Dili",
                "Varsayılan Altyazı Boyutu",
                "Dikey Konum",
                "Altyazı rengi",
                "Altyazı arka plan rengi",
                "Altyazı anahattı",
                "Otomatik eşitleme",
                "AutoSync uyumsuz altyazıları göster",
            ],
            "the reference's order"
        );
        assert_eq!(rows[0].group, "Altyazılar");
        assert_eq!(rows[0].value, "Türkçe");
        assert!(!rows[6].on && rows[7].on);
        assert!(rows.iter().take(8).all(|row| row.enabled));
        assert_eq!(rows[8].label, "Harici altyazı sağlayıcılar");
        assert!(!rows[8].enabled, "nothing to choose before the setup is read");
        assert_eq!((rows[1].value.as_str(), rows[2].value.as_str()), ("100%", "5%"), "the defaults, as the reference writes them");
        assert_eq!(rows[3].swatch, Some(0xffff_ffff));
        assert_eq!(rows[4].swatch, Some(0), "no band: transparent");
    }

    /// "Varsayılan Ses İzi" is the player page's "Ses" group, English until
    /// the daemon says otherwise -- also before the sound device is known.
    #[test]
    fn the_audio_language_is_on_the_sound_page_with_stremios_default() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let mut context = ctx(&prefs, &session);
        let language = |rows: Vec<Row>| rows.into_iter().find(|row| row.control == Control::AudioLanguage).unwrap();
        let row = language(rows(Category::Player, &context));
        assert_eq!(row.group, "Ses");
        assert_eq!(row.value, "English");
        assert_eq!(row.choices.len(), PREFERRED_LANGUAGES.len());
        assert!(!row.choices.iter().any(|choice| choice == "Kapalı"));
        context.audio_language = Some("tr");
        let row = language(rows(Category::Player, &context));
        assert_eq!((row.value.as_str(), row.selected), ("Türkçe", 0));
    }

    #[test]
    fn the_sound_rows_and_its_changes_are_the_film_panels() {
        let prefs = MediaPreferences::default();
        let session = session(false);
        let status = crate::screens::audio::tests::status_for_tests(AudioSetting::default());
        let mut context = ctx(&prefs, &session);
        context.audio = Some(&status);
        let rows = rows(Category::Playback, &context);
        let rows = &rows[2..];
        assert_eq!(
            controls(rows),
            [
                Control::AudioDevice,
                Control::AudioMode,
                Control::AudioFormat(AudioCodec::Ac3),
                Control::AudioFormat(AudioCodec::Eac3),
                Control::AudioFormat(AudioCodec::Dts),
                Control::Transcode,
            ]
        );
        assert!(rows.iter().all(|row| row.enabled));
        assert!(rows[0].value.starts_with("Otomatik · HDMI-A-2"));
        assert_eq!(rows[0].choices, ["Otomatik", "HDMI-A-2 · SONY TV", "Analog · rockchip-es8388"]);
        assert_eq!(rows[0].selected, 0);
        // Turning DTS off is what the film's panel sends for it.
        let change = audio_toggle(&status, Control::AudioFormat(AudioCodec::Dts)).unwrap();
        assert_eq!(change, audio::player_choose(&status, audio::PlayerAct::Format(AudioCodec::Dts)));
        assert_eq!(change.formats, Some(vec![AudioCodec::Ac3, AudioCodec::Eac3]));
        // The device, chosen from its list.
        let sony = audio_pick(&status, Control::AudioDevice, 1).unwrap();
        assert_eq!(sony.device, AudioDeviceChoice::Device { id: "display:fdea0000.hdmi".into() });
        let analog = audio_pick(&status, Control::AudioDevice, 2).unwrap();
        assert_eq!(analog.device, AudioDeviceChoice::Device { id: "alsa:rockchipes8388".into() });
        assert!(audio_pick(&status, Control::AudioDevice, 3).is_none(), "no such device");
        assert_eq!(audio_pick(&status, Control::AudioMode, 1).unwrap().mode, AudioMode::Pcm);
        // PCM only: nothing to choose about the form, and it says why.
        let pcm_status = crate::screens::audio::tests::status_for_tests(analog);
        context.audio = Some(&pcm_status);
        let rows = super::rows(Category::Playback, &context);
        let rows = &rows[2..];
        assert_eq!(controls(rows), [Control::AudioDevice, Control::AudioMode, Control::Transcode]);
        assert!(!rows[1].enabled && !rows[2].enabled);
        assert_eq!(rows[0].selected, 2, "the analog output, chosen by hand");
        assert_eq!(audio_pick(&pcm_status, Control::AudioDevice, 0).unwrap().device, AudioDeviceChoice::Auto);
    }
}
