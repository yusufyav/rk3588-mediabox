//! Which mode a film goes up at, where the display driver is asked.
//!
//! A mode that fits a film's rate and carries its colours may still not take
//! its picture: a frame larger than the mode is made smaller by the plane, and
//! how far, and at which pixel rate, is the driver's to say. No rule for it is
//! written down here. The offer gives the modes in the order they are wanted
//! ([`OutputOffer::film_modes`]); the display's owner asks the driver about
//! each with the film's own frame (`TEST_ONLY`) and the first one taken is
//! used ([`FilmModes`]).

use std::cmp::Reverse;

use crate::cadence::{Cadence, CadenceFit, fit, near};
use crate::{ContentMatch, OutputModeOffer, OutputOffer, OutputSetting, TimingKey};

impl OutputOffer {
    /// The modes a film may be shown at, best first, on a source whose driver
    /// is asked about each (`OutputLink::hdr_film_resizes`); none elsewhere.
    ///
    /// `first` is the mode the film is matched to, or the kept one, and stays
    /// first: what is chosen where the driver takes it does not change. After
    /// it, of the modes in the chosen size's shape that carry the film's
    /// colours:
    ///
    /// 1. those of the chosen size whose refresh fits the film, or nearly
    ///    (`cadence::near`): the picture stays as large as the display's;
    /// 2. those no smaller than `first` whose refresh fits;
    /// 3. the rest up to the chosen size, nearest to it first; at one size the
    ///    refresh that fits, then the slowest: it asks least of the driver;
    /// 4. those larger than the chosen size, nearest first;
    /// 5. those slower than the film, which leave frames of it out.
    pub fn film_modes(&self, setting: &OutputSetting, first: TimingKey, cadence: Cadence, hdr: bool) -> Vec<ContentMatch> {
        if !self.link.hdr_film_resizes {
            return Vec::new();
        }
        let (Some(base), Some(first)) = (self.resolve(setting.resolution), self.mode_by_key(first)) else {
            return Vec::new();
        };
        let area = |mode: &OutputModeOffer| u32::from(mode.width) * u32::from(mode.height);
        let shape = |mode: &OutputModeOffer| u32::from(mode.width) * 1000 / u32::from(mode.height).max(1);
        // One shape's sizes are a little apart: 3440x1440 and 2560x1080.
        let alike = |mode: &OutputModeOffer| shape(mode).abs_diff(shape(base)) * 100 <= shape(base);
        let natural = |mode: &OutputModeOffer| (mode.width, mode.height) == (base.width, base.height);
        let strict = |mode: &OutputModeOffer| fit(cadence, mode.refresh());
        let how = |mode: &OutputModeOffer| {
            strict(mode)
                .or_else(|| near(cadence, mode.refresh()).filter(|_| natural(mode)))
                .unwrap_or(CadenceFit::Uneven)
        };
        let slower = |mode: &OutputModeOffer| {
            let refresh = mode.refresh();
            how(mode) == CadenceFit::Uneven
                && u128::from(refresh.num) * u128::from(cadence.den) < u128::from(refresh.den) * u128::from(cadence.num)
        };
        let mut rest: Vec<&OutputModeOffer> = self
            .modes()
            .filter(|mode| {
                mode.timing_key != first.timing_key
                    && !mode.interlaced
                    && alike(mode)
                    && if hdr { self.hdr_colour(setting, mode).is_some() } else { self.colour(setting, mode).is_some() }
            })
            .collect();
        rest.sort_by_key(|mode| {
            let even = how(mode) != CadenceFit::Uneven;
            let larger = area(mode) > area(base);
            let place = if even && natural(mode) {
                0
            } else if slower(mode) {
                4
            } else if larger {
                3
            } else if even && area(mode) >= area(first) {
                1
            } else {
                2
            };
            (
                place,
                area(mode).abs_diff(area(base)),
                // Where frames are left out, the fewest.
                if place == 4 { Reverse(mode.refresh_mhz) } else { Reverse(0) },
                strict(mode).is_none(),
                how(mode).rank(),
                mode.refresh_mhz,
                mode.vic.is_none(),
                mode.label.clone(),
            )
        });
        std::iter::once(first)
            .chain(rest)
            .map(|mode| ContentMatch { timing_key: mode.timing_key, label: mode.label.clone(), fit: how(mode) })
            .collect()
    }
}

/// One film's modes as its display's owner goes through them. A mode refused
/// is not come back to, so that the same question has the same answer until
/// the film is matched anew, and the end is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilmModes {
    modes: Vec<TimingKey>,
    next: usize,
    refused: u32,
}

impl FilmModes {
    /// How many modes the driver may say yes to when asked and then refuse, in
    /// the commit or on the film's frames: each may be a change of the wire.
    pub const REFUSALS: u32 = 3;

    pub fn new(modes: Vec<TimingKey>) -> Self {
        Self { modes, next: 0, refused: 0 }
    }

    /// The first mode not refused so far that `takes` the film's frame. `None`:
    /// there is none.
    pub fn pick(&mut self, mut takes: impl FnMut(TimingKey) -> bool) -> Option<TimingKey> {
        while let Some(mode) = self.current() {
            if takes(mode) {
                return Some(mode);
            }
            self.next += 1;
        }
        None
    }

    /// The mode the film is to be at, as far as is known.
    pub fn current(&self) -> Option<TimingKey> {
        self.modes.get(self.next).copied()
    }

    /// `mode` was picked, and refused after all; whether another is left. Said
    /// again of the same mode, or of one that was not picked, it moves nothing.
    pub fn refused(&mut self, mode: TimingKey) -> bool {
        if self.current() == Some(mode) {
            self.refused += 1;
            self.next = if self.refused >= Self::REFUSALS { self.modes.len() } else { self.next + 1 };
        }
        self.current().is_some()
    }

    pub fn has(&self, mode: TimingKey) -> bool {
        self.modes.contains(&mode)
    }

    /// Whether `mode` is not the one the film was matched to: its daemon is to
    /// be told.
    pub fn instead(&self, mode: TimingKey) -> bool {
        self.modes.first() != Some(&mode) && self.has(mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ModeTiming;

    fn keys(n: u32) -> Vec<TimingKey> {
        (0..n)
            .map(|n| ModeTiming::new(100_000 + n, 1920, 2008, 2052, 2200, 0, 1080, 1084, 1089, 1125, 0, 0).key())
            .collect()
    }

    #[test]
    fn the_first_mode_the_driver_takes_is_used_and_stays() {
        let all = keys(4);
        let mut modes = FilmModes::new(all.clone());
        let mut asked = Vec::new();
        let mut driver = |mode: TimingKey| {
            asked.push(mode);
            mode == all[2]
        };
        assert_eq!(modes.pick(&mut driver), Some(all[2]));
        assert_eq!(modes.pick(&mut driver), Some(all[2]), "the same question again");
        assert_eq!(asked, [all[0], all[1], all[2], all[2]], "one refused is not asked about again");
        assert!(modes.instead(all[2]) && !modes.instead(all[0]));
    }

    #[test]
    fn taken_when_asked_and_refused_in_the_commit_the_next_is_tried_and_it_ends() {
        let all = keys(10);
        let mut modes = FilmModes::new(all.clone());
        let mut commits = Vec::new();
        while let Some(mode) = modes.pick(|_| true) {
            commits.push(mode);
            // A second frame refused at the same mode is the same refusal.
            let left = modes.refused(mode);
            assert_eq!(modes.refused(mode), left);
        }
        assert_eq!(commits, all[..FilmModes::REFUSALS as usize]);
        assert_eq!(modes.pick(|_| true), None, "over is over");
    }

    #[test]
    fn none_taken_is_none() {
        assert_eq!(FilmModes::new(keys(5)).pick(|_| false), None);
        assert_eq!(FilmModes::new(Vec::new()).pick(|_| true), None);
    }
}
