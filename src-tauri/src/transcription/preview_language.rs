//! Language choice for live captions when the user left it on automatic.
//!
//! Detecting the language runs the Whisper encoder a second time, so doing it
//! for every caption roughly doubles the encoder work. Once two captions in a
//! row agree the language is reused, and checked again now and then in case
//! the speaker switches. The final pass always detects on its own.

const AGREEING_DETECTIONS: usize = 2;
/// Captions decoded with a settled language before detecting again.
const RECHECK_AFTER: usize = 12;

#[derive(Default)]
pub struct PreviewLanguage {
    fixed: Option<String>,
    detected: Option<String>,
    agreeing: usize,
    reused: usize,
}

impl PreviewLanguage {
    /// `fixed` is the language chosen in Settings, if any.
    pub fn new(fixed: Option<String>) -> Self {
        Self {
            fixed,
            ..Self::default()
        }
    }

    /// Language for the next caption. `None` asks Whisper to detect it.
    pub fn next(&mut self) -> Option<String> {
        if self.fixed.is_some() {
            return self.fixed.clone();
        }
        if self.agreeing < AGREEING_DETECTIONS {
            return None;
        }
        if self.reused == RECHECK_AFTER {
            self.reused = 0;
            return None;
        }
        self.reused += 1;
        self.detected.clone()
    }

    /// Report what a detection returned. Only call this when `next` was `None`.
    pub fn record(&mut self, detected: Option<&str>) {
        let Some(language) = detected else {
            return;
        };
        if self.detected.as_deref() == Some(language) {
            self.agreeing += 1;
        } else {
            self.detected = Some(language.to_string());
            self.agreeing = 1;
            self.reused = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_language_is_never_detected() {
        let mut language = PreviewLanguage::new(Some("de".into()));
        assert_eq!(language.next().as_deref(), Some("de"));
        assert_eq!(language.next().as_deref(), Some("de"));
    }

    #[test]
    fn settles_after_two_agreeing_detections() {
        let mut language = PreviewLanguage::new(None);
        for detected in ["en", "de", "de"] {
            assert_eq!(language.next(), None);
            language.record(Some(detected));
        }
        assert_eq!(language.next().as_deref(), Some("de"));
    }

    #[test]
    fn rechecks_and_follows_a_switch() {
        let mut language = PreviewLanguage::new(None);
        language.record(Some("de"));
        language.record(Some("de"));
        for _ in 0..RECHECK_AFTER {
            assert_eq!(language.next().as_deref(), Some("de"));
        }
        assert_eq!(language.next(), None);
        language.record(Some("en"));
        // One differing detection is not enough to settle on it.
        assert_eq!(language.next(), None);
        language.record(Some("en"));
        assert_eq!(language.next().as_deref(), Some("en"));
    }
}
