//! Signing in to a Stremio account from the sofa.
//!
//! The web interface has had this since the beginning — `mediabox-ui`'s
//! `Account()` — and the control plane has always carried it: `MediaLogin`,
//! `MediaLogout`, and the provider block inside the status. What the native
//! shell was missing was the screen. This is that screen, and it is deliberately
//! the same account model as the web one rather than a second one: connected or
//! not, an address, a count of add-ons, and one button.
//!
//! The remote is the whole input. Two fields and one letter grid, because a
//! remote has one focus and a second grid would only be more to walk past — the
//! field the letters go into is whichever one the remote was last on.
//!
//! The password is held here as text because it has to be typed before it can
//! be sent, and it leaves here exactly once: into `MediaLogin`. It is never
//! drawn (see [`Account::password_mask`]), never logged, and cleared the moment
//! the attempt finishes, whichever way it went.

use serde_json::Value;

use crate::keyboard::{Edit, Grid};

/// Which field the letters are building.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// OpenSubtitles.com's application key, above the other two; only on
    /// its form.
    Key,
    Email,
    Password,
}

/// Where the remote is.
///
/// A flat top-to-bottom order — address, password, the grid, the button — so
/// Up and Down are the whole model and there is nowhere that Back is the only
/// way out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Field(Field),
    /// The switch beside the password that turns the bullets into letters.
    /// Reached by walking the caret off the right-hand end of the field, so
    /// it costs no extra row on a screen that is already tall.
    Show,
    Keys,
    Submit,
}

/// What the screen last heard about the account, from `/media/provider`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Session {
    pub authenticated: bool,
    pub email: String,
    /// None: not known.
    pub addons: Option<u64>,
    /// The account's own picture on Stremio, when it has one.
    pub avatar: Option<String>,
}

impl Session {
    /// Reads the provider block of a control-plane status.
    ///
    /// The same three fields the web interface reads, from the same place. An
    /// answer that does not carry them is a box that is not signed in, which is
    /// also what a box that has never been asked looks like.
    pub fn from_status(status: Option<&Value>) -> Self {
        let provider = status.and_then(|value| value.pointer("/media/provider"));
        Self {
            authenticated: provider
                .and_then(|p| p.get("authenticated"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            email: provider
                .and_then(|p| p.get("email"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            addons: provider
                .and_then(|p| p.get("addonCount"))
                .and_then(Value::as_u64),
            avatar: provider
                .and_then(|p| p.get("avatar"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_string),
        }
    }
}

/// One text field: what is in it, and where the next character goes.
///
/// The caret is counted in characters rather than bytes — an address can carry
/// anything a keyboard can produce, and a byte index into the middle of a
/// multi-byte character is a panic waiting for the first person who types one.
#[derive(Default)]
struct Entry {
    value: String,
    caret: usize,
}

impl Entry {
    fn len(&self) -> usize {
        self.value.chars().count()
    }

    fn byte_at(&self, caret: usize) -> usize {
        self.value
            .char_indices()
            .nth(caret)
            .map(|(at, _)| at)
            .unwrap_or(self.value.len())
    }

    fn insert(&mut self, c: char) -> bool {
        if self.len() >= 128 {
            return false;
        }
        let at = self.byte_at(self.caret);
        self.value.insert(at, c);
        self.caret += 1;
        true
    }

    fn backspace(&mut self) -> bool {
        if self.caret == 0 {
            return false;
        }
        let at = self.byte_at(self.caret - 1);
        self.value.remove(at);
        self.caret -= 1;
        true
    }

    fn clear(&mut self) -> bool {
        if self.value.is_empty() {
            return false;
        }
        self.value.clear();
        self.caret = 0;
        true
    }

    /// Left and right inside the text. Stops at the ends: a caret that wrapped
    /// from the end to the start is a caret nobody can follow.
    fn step(&mut self, dx: i32) -> bool {
        let next = (self.caret as i32 + dx).clamp(0, self.len() as i32) as usize;
        if next == self.caret {
            return false;
        }
        self.caret = next;
        true
    }

    fn before(&self) -> &str {
        &self.value[..self.byte_at(self.caret)]
    }

    fn after(&self) -> &str {
        &self.value[self.byte_at(self.caret)..]
    }

    fn wipe(&mut self) {
        // Zeros over the bytes first: clearing only forgets the length.
        // Zero is a valid UTF-8 byte, so the string stays a string.
        // Volatile, so the stores are not dropped as dead before `clear`.
        for byte in unsafe { self.value.as_bytes_mut() } {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        self.value.clear();
        self.value.shrink_to_fit();
        self.caret = 0;
    }
}

/// Which account the form signs in to.
///
/// One form for each, for the same remote. OpenSubtitles.com's has three
/// fields -- its application key, then the account -- and one button; all
/// three are needed, and a key already kept may be left empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Stremio,
    OpenSubtitles,
}

impl Kind {
    /// The field name above each box, and what the first box holds before
    /// anything is typed.
    pub fn labels(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Kind::Stremio => ("E-posta", "ornek@eposta.com", "Parola"),
            Kind::OpenSubtitles => ("Kullanıcı adı", "", "Şifre"),
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Kind::Stremio => "Stremio hesabı",
            Kind::OpenSubtitles => "OpenSubtitles.com",
        }
    }

    pub fn submit(self) -> &'static str {
        match self {
            Kind::Stremio => "Giriş yap",
            Kind::OpenSubtitles => "Kaydet",
        }
    }

    /// Where the remote starts.
    fn first(self) -> Field {
        match self {
            Kind::Stremio => Field::Email,
            Kind::OpenSubtitles => Field::Key,
        }
    }
}

/// What a pointer can be over on the account form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountTarget {
    Field(Field),
    Show,
    Submit,
    Key(usize, usize),
}

pub struct Account {
    pub kind: Kind,
    /// Counts the requests sent from the form, and every opening of it.
    ticket: u64,
    pub session: Session,
    pub focus: Focus,
    /// Which field the grid types into. Kept across a trip to the letters so
    /// that Back from the grid comes home to the field it was serving.
    pub field: Field,
    key: Entry,
    /// OpenSubtitles.com: a key is kept already, so its box may stay empty.
    key_kept: bool,
    email: Entry,
    password: Entry,
    pub keys: Grid,
    /// True while a login or a logout is in flight. A second press must not
    /// send a second one.
    pub busy: bool,
    /// Whether the password is drawn as itself rather than as bullets. Reset
    /// every time the form is opened: a secret left readable on a television
    /// is a secret on a television.
    show: bool,
    /// One short line under the button. Never carries the password, and never
    /// carries whatever the server said about it verbatim beyond its message.
    pub notice: String,
}

impl Account {
    pub fn new() -> Self {
        Self {
            kind: Kind::Stremio,
            ticket: 0,
            session: Session::default(),
            focus: Focus::Field(Field::Email),
            field: Field::Email,
            show: false,
            key: Entry::default(),
            key_kept: false,
            email: Entry::default(),
            password: Entry::default(),
            keys: Grid::text(),
            busy: false,
            notice: String::new(),
        }
    }

    /// Opened from the settings screen. The form starts empty every time: a
    /// half-typed address from last week is not a convenience.
    pub fn open(&mut self, status: Option<&Value>) {
        self.open_as(Kind::Stremio, status);
    }

    /// Opened for one of OpenSubtitles.com's forms, or Stremio's.
    pub fn open_as(&mut self, kind: Kind, status: Option<&Value>) {
        self.kind = kind;
        // An answer to the form as it was opened before is not this one's.
        self.ticket += 1;
        self.session = Session::from_status(status);
        self.focus = Focus::Field(kind.first());
        self.field = kind.first();
        self.key_kept = status
            .and_then(|v| v.pointer("/media/opensubtitles/keySet"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.key.wipe();
        self.email.wipe();
        self.forget_password();
        self.show = false;
        self.busy = false;
        self.notice.clear();
    }

    /// Whether the password is drawn as itself.
    pub fn showing(&self) -> bool {
        self.show
    }

    /// The only way the password leaves this struct, and the only caller is the
    /// login request itself.
    pub fn password(&self) -> &str {
        &self.password.value
    }

    pub fn email(&self) -> &str {
        &self.email.value
    }

    /// OpenSubtitles.com's key as typed; empty keeps the one kept.
    pub fn key(&self) -> &str {
        &self.key.value
    }

    pub fn key_kept(&self) -> bool {
        self.key_kept
    }

    /// Wipe it -- and the key with it. Called after every attempt,
    /// successful or not.
    pub fn forget_password(&mut self) {
        self.password.wipe();
        self.key.wipe();
    }

    /// What the panel is allowed to draw for the password: bullets, a length,
    /// and where the caret sits in them. Never the text.
    pub fn password_mask(&self) -> String {
        if self.show {
            format!("{}{}", self.password.before(), self.password.after())
        } else {
            "•".repeat(self.password.len())
        }
    }

    /// The two halves of what the panel draws, split at the caret.
    pub fn split(&self, field: Field) -> (String, String) {
        let entry = self.entry(field);
        match field {
            // A key is typed against a page that shows it: drawn as itself
            // while it is typed, and never again once it is kept.
            Field::Key | Field::Email => (entry.before().to_string(), entry.after().to_string()),
            // The mask is split by count, so the caret lands between the same
            // two bullets it would land between letters.
            Field::Password if self.show => {
                (entry.before().to_string(), entry.after().to_string())
            }
            Field::Password => (
                "•".repeat(entry.caret),
                "•".repeat(entry.len().saturating_sub(entry.caret)),
            ),
        }
    }

    fn entry(&self, field: Field) -> &Entry {
        match field {
            Field::Key => &self.key,
            Field::Email => &self.email,
            Field::Password => &self.password,
        }
    }

    pub fn can_submit(&self) -> bool {
        !self.busy && self.blocked_because().is_empty()
    }

    /// Why the button is not available, for the line under it. Empty when it is.
    pub fn blocked_because(&self) -> &'static str {
        let name = self.email.value.trim().is_empty();
        let secret = self.password.value.is_empty();
        if self.busy {
            ""
        } else if self.kind == Kind::Stremio {
            if name {
                "E-posta girin"
            } else if secret {
                "Parola girin"
            } else {
                ""
            }
        } else if self.key.value.trim().is_empty() && !self.key_kept {
            "API anahtarı girin"
        } else if name {
            "Kullanıcı adı girin"
        } else if secret {
            "Şifre girin"
        } else {
            ""
        }
    }

    fn text_mut(&mut self) -> &mut Entry {
        match self.field {
            Field::Key => &mut self.key,
            Field::Email => &mut self.email,
            Field::Password => &mut self.password,
        }
    }

    /// Moves the remote. Returns whether anything changed.
    pub fn step(&mut self, dx: i32, dy: i32) -> bool {
        match self.focus {
            // Left and right move the caret inside the text. There is one
            // column of fields, so sideways has nothing else to mean here, and
            // a person who mistypes the middle of an address should not have to
            // delete the end of it to reach the mistake.
            Focus::Field(Field::Key) => {
                if dx != 0 {
                    return self.key.step(dx);
                }
                if dy > 0 {
                    self.focus = Focus::Field(Field::Email);
                    self.field = Field::Email;
                    return true;
                }
                false
            }
            Focus::Field(Field::Email) => {
                if dx != 0 {
                    return self.email.step(dx);
                }
                if dy < 0 && self.kind == Kind::OpenSubtitles {
                    self.focus = Focus::Field(Field::Key);
                    self.field = Field::Key;
                    return true;
                }
                if dy > 0 {
                    self.focus = Focus::Field(Field::Password);
                    self.field = Field::Password;
                    return true;
                }
                false
            }
            Focus::Field(Field::Password) => {
                if dx != 0 {
                    if self.password.step(dx) {
                        return true;
                    }
                    // The caret is already at the end; one more Right is the
                    // switch rather than nothing happening.
                    if dx > 0 {
                        self.focus = Focus::Show;
                        return true;
                    }
                    return false;
                }
                if dy < 0 {
                    self.focus = Focus::Field(Field::Email);
                    self.field = Field::Email;
                    return true;
                }
                if dy > 0 {
                    self.keys.enter(false);
                    self.focus = Focus::Keys;
                    return true;
                }
                false
            }
            Focus::Show => {
                if dx < 0 {
                    self.focus = Focus::Field(Field::Password);
                    self.field = Field::Password;
                    return true;
                }
                if dy < 0 {
                    self.focus = Focus::Field(Field::Email);
                    self.field = Field::Email;
                    return true;
                }
                if dy > 0 {
                    self.keys.enter(false);
                    self.focus = Focus::Keys;
                    return true;
                }
                false
            }
            Focus::Keys => {
                if self.keys.step(dx, dy) {
                    return true;
                }
                // Off the top of the grid is the field it is typing into; off
                // the bottom is the button. Both are where a viewer is looking.
                if dy < 0 && self.keys.at_top() {
                    self.focus = Focus::Field(self.field);
                    return true;
                }
                if dy > 0 && self.keys.at_bottom() {
                    self.focus = Focus::Submit;
                    return true;
                }
                false
            }
            Focus::Submit => {
                if dy < 0 {
                    self.keys.enter(true);
                    self.focus = Focus::Keys;
                    return true;
                }
                false
            }
        }
    }

    /// The remote's focus onto what a pointer is over, as Up, Down and Ok
    /// would bring it there: a field is also the field the letters type
    /// into, as walking onto it makes it.
    pub fn point(&mut self, target: AccountTarget) -> crate::pointer::Aim {
        use crate::pointer::Aim;
        let before = (self.focus, self.field, self.keys.row(), self.keys.col());
        match target {
            AccountTarget::Field(Field::Key) if self.kind == Kind::Stremio => return Aim::Refused,
            AccountTarget::Field(field) => {
                self.focus = Focus::Field(field);
                self.field = field;
            }
            AccountTarget::Show => self.focus = Focus::Show,
            // While a sign-in runs the button is "Bağlanıyor…" and takes
            // nothing, as it is drawn.
            AccountTarget::Submit if self.busy => return Aim::Refused,
            AccountTarget::Submit => self.focus = Focus::Submit,
            AccountTarget::Key(row, col) => {
                if !self.keys.point(row, col) {
                    return Aim::Refused;
                }
                self.focus = Focus::Keys;
            }
        }
        if before == (self.focus, self.field, self.keys.row(), self.keys.col()) {
            Aim::Here
        } else {
            Aim::Moved
        }
    }

    /// Ok. `Submit` is the caller's cue to send the login; everything else is
    /// answered here.
    pub fn press(&mut self) -> Press {
        match self.focus {
            // Ok on a field is "type into this one": it chooses the field and
            // puts the remote on the letters in one press.
            Focus::Field(field) => {
                self.field = field;
                self.keys.enter(false);
                self.focus = Focus::Keys;
                Press::Changed
            }
            Focus::Show => {
                self.show = !self.show;
                Press::Changed
            }
            Focus::Keys => {
                let Some(edit) = self.keys.press() else {
                    return Press::Nothing;
                };
                match edit {
                    Edit::Handled => {}
                    // The cap inside `Entry::insert` is what stops a stuck
                    // remote growing a string without end, and bounds what goes
                    // over the socket.
                    Edit::Insert(c) => {
                        self.text_mut().insert(c);
                    }
                    Edit::Backspace => {
                        self.text_mut().backspace();
                    }
                    Edit::Clear => {
                        self.text_mut().clear();
                    }
                }
                self.notice.clear();
                Press::Changed
            }
            Focus::Submit => {
                if self.busy {
                    return Press::Nothing;
                }
                let reason = self.blocked_because();
                if !reason.is_empty() {
                    self.notice = reason.to_string();
                    return Press::Changed;
                }
                Press::SignIn
            }
        }
    }

    /// A character from a real keyboard.
    ///
    /// The letter grid is for a remote; a person with a keyboard plugged in
    /// should not have to walk to the letters, and an address is exactly the
    /// thing nobody wants to spell out with five buttons. It types into the
    /// field the remote is on -- or, while the remote is down on the grid, the
    /// field the grid is serving -- and does not move the focus, so somebody
    /// who starts typing and then reaches for the remote finds it where they
    /// left it.
    pub fn typed(&mut self, c: char) -> bool {
        if self.busy {
            return false;
        }
        if c == '\u{8}' || c == '\u{7f}' {
            return self.text_mut().backspace();
        }
        if c == '\r' || c == '\n' {
            // Enter is the button, wherever the focus happens to be.
            return false;
        }
        if c.is_control() {
            return false;
        }
        if !self.text_mut().insert(c) {
            return false;
        }
        self.notice.clear();
        true
    }

    /// Enter, from a real keyboard: submit if it can, say why if it cannot.
    pub fn typed_enter(&mut self) -> Press {
        if self.busy {
            return Press::Nothing;
        }
        let reason = self.blocked_because();
        if !reason.is_empty() {
            self.notice = reason.to_string();
            return Press::Changed;
        }
        Press::SignIn
    }

    /// Back, from inside the screen. False means there is nothing left to back
    /// out of and the route should pop — which is how the settings screen is
    /// reached again, and why this is never a trap.
    pub fn dismiss(&mut self) -> bool {
        match self.focus {
            Focus::Keys | Focus::Submit | Focus::Show => {
                self.focus = Focus::Field(self.field);
                true
            }
            Focus::Field(_) => false,
        }
    }

    /// A request leaves the form: busy, and the answer it is waited for
    /// by -- an answer with another ticket is not this form's.
    pub fn begin(&mut self, what: &str) -> u64 {
        self.busy = true;
        self.notice = what.to_string();
        self.ticket += 1;
        self.ticket
    }

    /// Whether this answer is the one the form is waiting for.
    pub fn awaits(&self, ticket: Option<u64>) -> bool {
        self.busy && ticket == Some(self.ticket)
    }

    /// Anything secret still typed in.
    pub fn holds_secret(&self) -> bool {
        !self.password.value.is_empty() || !self.key.value.is_empty()
    }

    /// Whether the field being typed into has anything in it.
    pub fn holds_text(&mut self) -> bool {
        self.text_mut().len() > 0
    }

    /// The answer to a login. The password goes either way. `lost`: the
    /// change could not be written down, and goes at the next start.
    pub fn signed_in(&mut self, status: Option<&Value>, lost: bool) {
        self.busy = false;
        self.forget_password();
        self.session = Session::from_status(status);
        self.notice = self.said(lost);
        self.focus = Focus::Field(self.kind.first());
        self.field = self.kind.first();
    }

    /// What a change of the Stremio session says, from the form or not.
    pub fn said(&self, lost: bool) -> String {
        match (self.session.authenticated, lost) {
            (true, false) => "Hesap bağlandı".into(),
            (true, true) => "Hesap bağlandı, ama oturum kaydedilemedi: cihaz yeniden başlayınca giriş gerekecek".into(),
            (false, false) => String::new(),
            (false, true) => "Çıkış yapıldı, ama kaydedilemedi: cihaz yeniden başlayınca hesap geri gelebilir".into(),
        }
    }

    pub fn failed(&mut self, why: &str) {
        self.busy = false;
        self.forget_password();
        // Whatever went wrong, the thing that was typed is not part of the
        // explanation.
        self.notice = format!("Giriş başarısız: {}", short_reason(why));
        self.focus = Focus::Field(self.kind.first());
        self.field = self.kind.first();
    }

    /// OpenSubtitles.com's answer: kept, or refused in words already the
    /// viewer's. The secret goes either way; the name stays for a retry.
    pub fn opensubtitles_answered(&mut self, said: &str, kept: bool) {
        self.busy = false;
        self.forget_password();
        self.notice = said.to_string();
        if kept {
            self.email.wipe();
            self.key_kept = true;
        }
        self.focus = Focus::Field(self.kind.first());
        self.field = self.kind.first();
    }

    /// A fresh status while the screen is open, from the timer that already
    /// polls the control plane. It must not move the remote or wipe the form.
    pub fn refresh(&mut self, status: Option<&Value>) -> bool {
        if self.busy {
            return false;
        }
        let session = Session::from_status(status);
        if session == self.session {
            return false;
        }
        self.session = session;
        true
    }
}

/// One line a person can act on, out of whatever the machinery said.
///
/// A refused sign-in arrives as a daemon message wrapping a worker message
/// wrapping the provider's own, and the provider's is the only part that
/// answers the question. Measured on the appliance, a wrong password reads:
///
///     media worker HTTP 502 Bad Gateway: {"error": {"code": "UPSTREAM_FAILED",
///     "message": "login failed: Wrong passphrase", "details": {...}}}
///
/// Put on a television that is a wall of JSON running off the bottom of the
/// panel, which tells a viewer nothing and hides the two words that would.
fn short_reason(raw: &str) -> String {
    // The innermost "message" is the provider's own.
    let deepest = raw
        .rmatch_indices("\"message\"")
        .next()
        .and_then(|(at, _)| json_string_after(&raw[at..]))
        .unwrap_or_default();
    let detail = if deepest.is_empty() { raw } else { &deepest };
    let lowered = detail.to_lowercase();

    for (needle, say) in [
        ("wrong passphrase", "e-posta veya parola hatalı"),
        ("wrong password", "e-posta veya parola hatalı"),
        ("user not found", "bu e-postayla bir hesap yok"),
        ("unauthorized", "e-posta veya parola hatalı"),
        ("urlopen", "Stremio'ya ulaşılamadı"),
        ("unreachable", "Stremio'ya ulaşılamadı"),
        ("temporary failure", "ağ şu an kullanılamıyor"),
        ("timed out", "Stremio zamanında yanıt vermedi"),
        ("timeout", "Stremio zamanında yanıt vermedi"),
        ("zaman aşımı", "Stremio zamanında yanıt vermedi"),
        (
            "media_worker_unavailable",
            "cihazın medya servisi çalışmıyor",
        ),
        (
            "denetim düzlemine ulaşılamadı",
            "cihazın denetim servisi yanıt vermiyor",
        ),
    ] {
        if lowered.contains(needle) {
            return say.to_string();
        }
    }

    // Nothing recognised. Take the prose before the machinery starts and cap
    // it, so an unknown fault is still one readable line.
    let prose = detail.split(['{', '\n']).next().unwrap_or("").trim();
    let prose = prose.trim_end_matches([':', ' ']);
    if prose.is_empty() {
        return "beklenmeyen bir hata".into();
    }
    let mut out: String = prose.chars().take(60).collect();
    if prose.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// The value of a `"message": "..."` at the start of this slice, unescaped
/// just enough to read.
fn json_string_after(slice: &str) -> Option<String> {
    let colon = slice.find(':')?;
    let rest = slice[colon + 1..].trim_start();
    let mut chars = rest.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    let mut escaped = false;
    for c in chars {
        if escaped {
            out.push(match c {
                'n' => '\n',
                't' => ' ',
                other => other,
            });
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// What Ok meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Nothing,
    Changed,
    SignIn,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_pointer_on_the_form_is_the_remote_on_it_and_ok_is_its_ok() {
        use crate::pointer::Aim;
        let mut account = Account::new();
        // The password field: the focus and the field the letters type into.
        assert_eq!(
            account.point(AccountTarget::Field(Field::Password)),
            Aim::Moved
        );
        assert_eq!(
            (account.focus, account.field),
            (Focus::Field(Field::Password), Field::Password)
        );
        assert_eq!(
            account.point(AccountTarget::Field(Field::Password)),
            Aim::Here
        );
        // Its Ok: onto the letters.
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.focus, Focus::Keys);
        // A letter, and its Ok types it into the password.
        let (row, col) = account
            .keys
            .rows()
            .iter()
            .enumerate()
            .find_map(|(r, keys)| {
                keys.iter()
                    .position(|cap| *cap == crate::keyboard::Cap::Letter('k'))
                    .map(|c| (r, c))
            })
            .expect("k");
        assert_eq!(account.point(AccountTarget::Key(row, col)), Aim::Moved);
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.password(), "k");
        assert_eq!(
            account.point(AccountTarget::Key(99, 0)),
            Aim::Refused,
            "no such key"
        );
        // "Göster", and its Ok shows the password.
        assert_eq!(account.point(AccountTarget::Show), Aim::Moved);
        assert_eq!(account.press(), Press::Changed);
        assert!(account.showing());
        // The button: with no address, Ok says why -- as the remote's does.
        assert_eq!(account.point(AccountTarget::Submit), Aim::Moved);
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.notice, "E-posta girin");
        // Back from the button is the field, then the screen's to leave.
        assert!(account.dismiss());
        assert_eq!(account.focus, Focus::Field(Field::Password));
        assert!(!account.dismiss());
        // While a sign-in runs the button takes nothing.
        account.busy = true;
        assert_eq!(account.point(AccountTarget::Submit), Aim::Refused);
        assert_eq!(
            account.focus,
            Focus::Field(Field::Password),
            "nothing moved"
        );
    }

    fn connected() -> Value {
        json!({"media": {"provider": {
            "authenticated": true, "email": "someone@example.com", "addonCount": 7
        }}})
    }

    fn typed(account: &mut Account, text: &str) {
        for wanted in text.chars() {
            let found = account
                .keys
                .rows()
                .iter()
                .enumerate()
                .find_map(|(r, row)| {
                    row.iter()
                        .position(|cap| *cap == crate::keyboard::Cap::Letter(wanted))
                        .map(|c| (r, c))
                })
                .unwrap_or_else(|| panic!("no key for {wanted:?}"));
            account.focus = Focus::Keys;
            account.keys.enter(false);
            while account.keys.row() < found.0 {
                account.keys.step(0, 1);
            }
            while account.keys.col() < found.1 {
                account.keys.step(1, 0);
            }
            while account.keys.col() > found.1 {
                account.keys.step(-1, 0);
            }
            account.press();
        }
    }

    #[test]
    fn a_box_that_was_never_asked_is_not_signed_in() {
        let account = Account::new();
        assert!(!account.session.authenticated);
        assert!(!Session::from_status(None).authenticated);
        assert!(!Session::from_status(Some(&json!({}))).authenticated);
    }

    #[test]
    fn a_connected_box_carries_the_address_and_the_count() {
        let session = Session::from_status(Some(&connected()));
        assert!(session.authenticated);
        assert_eq!(session.email, "someone@example.com");
        assert_eq!(session.addons, Some(7));
    }

    /// The whole reason the screen exists: an address has to be enterable with
    /// five buttons.
    #[test]
    fn an_address_can_be_typed_with_the_remote() {
        let mut account = Account::new();
        typed(&mut account, "a@b.c");
        assert_eq!(account.email(), "a@b.c");
    }

    #[test]
    fn the_password_is_never_drawn() {
        let mut account = Account::new();
        account.field = Field::Password;
        typed(&mut account, "hunter2");
        assert_eq!(account.password(), "hunter2");
        assert_eq!(account.password_mask(), "•••••••");
        assert!(!account.password_mask().contains('h'));
        assert_eq!(account.password_mask().chars().count(), 7);
    }

    /// Whatever happened, what was typed does not stay in the process.
    #[test]
    fn the_password_is_forgotten_after_every_attempt() {
        for outcome in 0..2 {
            let mut account = Account::new();
            account.field = Field::Password;
            typed(&mut account, "abc");
            assert!(!account.password().is_empty());
            if outcome == 0 {
                account.signed_in(Some(&connected()), false);
            } else {
                account.failed("yanlış parola");
            }
            assert!(account.password().is_empty(), "outcome {outcome}");
            assert!(account.password_mask().is_empty());
            assert!(!account.busy);
        }
    }

    /// Measured on the appliance: this is exactly what a wrong password looks
    /// like by the time it reaches the television.
    #[test]
    fn a_refusal_is_one_line_a_person_can_act_on() {
        let raw = concat!(
            r#"media worker HTTP 502 Bad Gateway: {"error": {"code": "UPSTREAM_FAILED", "#,
            r#""message": "login failed: Wrong passphrase", "details": {"call": "login"}}}"#
        );
        let mut account = Account::new();
        account.failed(raw);
        assert_eq!(
            account.notice,
            "Giriş başarısız: e-posta veya parola hatalı"
        );
        // None of the machinery reaches the panel.
        for leak in ["{", "502", "UPSTREAM_FAILED", "Bad Gateway", "details"] {
            assert!(
                !account.notice.contains(leak),
                "{leak} leaked: {}",
                account.notice
            );
        }
    }

    #[test]
    fn an_unreachable_provider_says_so() {
        assert_eq!(
            short_reason("UPSTREAM_FAILED api.strem.io is unreachable"),
            "Stremio'ya ulaşılamadı"
        );
        assert_eq!(
            short_reason("MEDIA_WORKER_UNAVAILABLE"),
            "cihazın medya servisi çalışmıyor"
        );
        assert_eq!(
            short_reason("denetim düzlemine ulaşılamadı: connection refused"),
            "cihazın denetim servisi yanıt vermiyor"
        );
    }

    /// An unknown fault is still one readable line, not a wall of JSON.
    #[test]
    fn an_unrecognised_fault_is_still_one_short_line() {
        let out = short_reason(r#"something new went wrong: {"error": {"deep": "detail"}}"#);
        assert_eq!(out, "something new went wrong");
        let long = "x".repeat(200);
        let capped = short_reason(&long);
        assert!(capped.chars().count() <= 61, "{}", capped.chars().count());
        assert_eq!(short_reason("{}"), "beklenmeyen bir hata");
    }

    /// A person with a keyboard plugged in should not have to walk to the
    /// letters to spell out an address.
    #[test]
    fn a_real_keyboard_types_into_the_field_the_remote_is_on() {
        let mut account = Account::new();
        for c in "someone@example.com".chars() {
            assert!(account.typed(c));
        }
        assert_eq!(account.email(), "someone@example.com");
        assert!(account.password().is_empty());

        // And it does not move the remote.
        assert_eq!(account.focus, Focus::Field(Field::Email));

        account.step(0, 1);
        for c in "Secret1".chars() {
            assert!(account.typed(c));
        }
        assert_eq!(account.password(), "Secret1");
        assert_eq!(account.password_mask(), "•••••••");
        assert_eq!(account.email(), "someone@example.com");
    }

    /// While the remote is down on the grid, typing still goes to the field
    /// the grid is serving rather than nowhere.
    #[test]
    fn typing_follows_the_field_the_grid_is_serving() {
        let mut account = Account::new();
        account.field = Field::Password;
        account.focus = Focus::Keys;
        assert!(account.typed('x'));
        assert_eq!(account.password(), "x");
        assert_eq!(
            account.focus,
            Focus::Keys,
            "typing must not move the remote"
        );
    }

    #[test]
    fn backspace_and_enter_behave() {
        let mut account = Account::new();
        assert!(!account.typed('\u{8}'), "nothing to delete");
        account.typed('a');
        assert!(account.typed('\u{8}'));
        assert!(account.email().is_empty());
        // Control characters are not letters.
        assert!(!account.typed('\t'));

        assert_eq!(account.typed_enter(), Press::Changed);
        assert_eq!(account.notice, "E-posta girin");
        for c in "a@b.co".chars() {
            account.typed(c);
        }
        account.field = Field::Password;
        account.typed('x');
        assert_eq!(account.typed_enter(), Press::SignIn);
    }

    #[test]
    fn a_keyboard_cannot_send_a_second_login_while_one_is_in_flight() {
        let mut account = Account::new();
        account.begin("Bağlanıyor…");
        assert!(!account.typed('a'));
        assert_eq!(account.typed_enter(), Press::Nothing);
    }

    /// Reported from the television: a mistake in the middle of an address
    /// could only be reached by deleting everything after it.
    #[test]
    fn the_caret_walks_into_the_middle_of_the_text() {
        let mut account = Account::new();
        for c in "aXb@c.co".chars() {
            account.typed(c);
        }
        // Six left presses put the caret just after the X.
        for _ in 0..6 {
            assert!(account.step(-1, 0));
        }
        assert!(account.typed('\u{8}'), "delete the X where it is");
        assert_eq!(account.email(), "ab@c.co");

        // And typing lands where the caret is, not at the end.
        assert!(account.typed('!'));
        assert_eq!(account.email(), "a!b@c.co");

        // The ends hold.
        for _ in 0..20 {
            account.step(-1, 0);
        }
        assert!(!account.step(-1, 0));
        assert!(!account.typed('\u{8}'), "nothing before the start");
        for _ in 0..20 {
            account.step(1, 0);
        }
        assert!(!account.step(1, 0));
    }

    /// The panel draws the caret between two halves, and for the password both
    /// halves are bullets — the letters still never leave this file.
    #[test]
    fn the_panel_gets_the_text_split_at_the_caret() {
        let mut account = Account::new();
        for c in "ab@c".chars() {
            account.typed(c);
        }
        account.step(-1, 0);
        assert_eq!(account.split(Field::Email), ("ab@".into(), "c".into()));

        // Down to the password field, the way the remote gets there, so the
        // caret that moves is the one being edited.
        account.step(0, 1);
        assert_eq!(account.focus, Focus::Field(Field::Password));
        for c in "hunter2".chars() {
            account.typed(c);
        }
        account.step(-1, 0);
        account.step(-1, 0);
        let (before, after) = account.split(Field::Password);
        assert_eq!((before.as_str(), after.as_str()), ("•••••", "••"));
        for half in [&before, &after] {
            assert!(half.chars().all(|c| c == '•'), "{half}");
        }
    }

    /// Each field keeps its own caret, so moving between them does not drag
    /// one along.
    #[test]
    fn the_two_fields_keep_their_own_carets() {
        let mut account = Account::new();
        for c in "abcd".chars() {
            account.typed(c);
        }
        account.step(-1, 0);
        account.step(-1, 0);
        account.step(0, 1);
        assert_eq!(account.focus, Focus::Field(Field::Password));
        for c in "xy".chars() {
            account.typed(c);
        }
        assert_eq!(account.password(), "xy");
        assert!(account.step(0, -1));
        assert_eq!(account.focus, Focus::Field(Field::Email));
        assert!(account.typed('Z'));
        assert_eq!(account.email(), "abZcd", "the e-mail caret stayed put");
    }

    #[test]
    fn a_failure_never_repeats_what_was_typed() {
        let mut account = Account::new();
        account.field = Field::Password;
        typed(&mut account, "abc");
        account.failed("kimlik doğrulanamadı");
        assert!(!account.notice.contains("abc"));
        assert!(account.notice.contains("kimlik doğrulanamadı"));
    }

    #[test]
    fn an_empty_credential_does_not_send_a_login() {
        let mut account = Account::new();
        account.focus = Focus::Submit;
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.notice, "E-posta girin");
        assert!(!account.can_submit());

        typed(&mut account, "a@b.c");
        account.focus = Focus::Submit;
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.notice, "Parola girin");

        account.field = Field::Password;
        typed(&mut account, "x");
        assert!(account.can_submit());
        account.focus = Focus::Submit;
        assert_eq!(account.press(), Press::SignIn);
    }

    #[test]
    fn a_second_press_while_busy_sends_nothing() {
        let mut account = Account::new();
        typed(&mut account, "a@b.c");
        account.field = Field::Password;
        typed(&mut account, "x");
        account.begin("Bağlanıyor…");
        account.focus = Focus::Submit;
        assert_eq!(account.press(), Press::Nothing);
        assert!(!account.can_submit());
    }

    /// Up and down, top to bottom, and every stop reachable from the one above.
    #[test]
    fn the_remote_walks_the_screen_top_to_bottom_and_back() {
        let mut account = Account::new();
        assert_eq!(account.focus, Focus::Field(Field::Email));
        assert!(account.step(0, 1));
        assert_eq!(account.focus, Focus::Field(Field::Password));
        assert!(account.step(0, 1));
        assert_eq!(account.focus, Focus::Keys);
        for _ in 0..40 {
            account.step(0, 1);
        }
        assert_eq!(account.focus, Focus::Submit);
        assert!(account.step(0, -1));
        assert_eq!(account.focus, Focus::Keys);
        // Up off the top of the grid comes back to the field it was typing
        // into, which is the one the walk down came through.
        while account.focus == Focus::Keys {
            assert!(account.step(0, -1));
        }
        assert_eq!(account.focus, Focus::Field(Field::Password));
        assert!(account.step(0, -1));
        assert_eq!(account.focus, Focus::Field(Field::Email));
        assert!(!account.step(0, -1), "nothing above the first field");
    }

    /// Back gets out of the letters, and then out of the screen. Neither is a
    /// surprise and neither is a trap.
    #[test]
    fn back_leaves_the_letters_before_it_leaves_the_screen() {
        let mut account = Account::new();
        account.field = Field::Password;
        account.focus = Focus::Keys;
        assert!(account.dismiss(), "the first Back stays on the screen");
        assert_eq!(account.focus, Focus::Field(Field::Password));
        assert!(!account.dismiss(), "the second Back pops the route");

        account.focus = Focus::Submit;
        assert!(account.dismiss());
        assert_eq!(account.focus, Focus::Field(Field::Password));
    }

    /// Ok on a field is "type into this one".
    #[test]
    fn choosing_a_field_puts_the_remote_on_the_letters() {
        let mut account = Account::new();
        account.focus = Focus::Field(Field::Password);
        assert_eq!(account.press(), Press::Changed);
        assert_eq!(account.focus, Focus::Keys);
        assert_eq!(account.field, Field::Password);
        typed(&mut account, "z");
        assert_eq!(account.password(), "z");
        assert!(
            account.email().is_empty(),
            "the letters went to one field only"
        );
    }

    /// The screen is polled while it is open. That must not move the remote or
    /// throw away half a typed address.
    #[test]
    fn a_refresh_does_not_disturb_a_form_being_filled() {
        let mut account = Account::new();
        typed(&mut account, "a@b.c");
        account.focus = Focus::Submit;
        assert!(account.refresh(Some(&connected())));
        assert_eq!(account.email(), "a@b.c");
        assert_eq!(account.focus, Focus::Submit);
        assert!(
            !account.refresh(Some(&connected())),
            "no change, no repaint"
        );
    }

    #[test]
    fn a_refresh_is_ignored_while_a_login_is_in_flight() {
        let mut account = Account::new();
        account.begin("Bağlanıyor…");
        assert!(!account.refresh(Some(&connected())));
        assert!(!account.session.authenticated);
    }

    #[test]
    fn opening_the_screen_starts_from_empty() {
        let mut account = Account::new();
        typed(&mut account, "a@b.c");
        account.field = Field::Password;
        typed(&mut account, "secret");
        account.open(Some(&connected()));
        assert!(account.email().is_empty());
        assert!(account.password().is_empty());
        assert_eq!(account.focus, Focus::Field(Field::Email));
        assert!(account.session.authenticated);
    }
}
