//! Einzeln abschaltbare Neuerungen beim Laden (0.43.0).
//!
//! Alle sind ab Werk an. Wer eine Sendung mit und ohne eine davon vergleicht, sieht im Protokoll,
//! was sie bringt: Der Stand jedes Schalters steht dort alle zwei Minuten und bei jeder Änderung.

use serde::{Deserialize, Serialize};

use crate::codes;

/// Ein Schalter der [`Tuning`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Switch {
    CartStock,
    SpareTitles,
    Gentle,
    ReuseMeasured,
    PromptAir,
}

impl Switch {
    pub const ALL: [Self; 5] = [
        Self::CartStock,
        Self::SpareTitles,
        Self::Gentle,
        Self::ReuseMeasured,
        Self::PromptAir,
    ];

    /// Name im Protokoll, Wert 1 = an.
    pub fn code(self) -> &'static str {
        match self {
            Self::CartStock => codes::OPTION_CART_STOCK,
            Self::SpareTitles => codes::OPTION_SPARE_TITLES,
            Self::Gentle => codes::OPTION_GENTLE_LOADING,
            Self::ReuseMeasured => codes::OPTION_REUSE_MEASURED,
            Self::PromptAir => codes::OPTION_PROMPT_AIR,
        }
    }
}

/// Stand aller Schalter. Aus heißt: Verhalten wie vor der Neuerung.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    /// Carts aller Sätze im Speicher halten, soweit er reicht. Aus: nur der offene Satz und
    /// höchstens 768 MB.
    pub cart_stock: bool,
    /// Mehrere kommende Titel bereithalten. Aus: nur der nächste.
    pub spare_titles: bool,
    /// Auf wenigen Kernen mit Pausen laden ([`woa_engine::pace`]).
    pub gentle: bool,
    /// Gemessene Titel beim Laden nicht noch einmal messen.
    pub reuse_measured: bool,
    /// Der Weg zum Sendeprozess hat Vorrang (Windows). Gilt ab der nächsten Sendung.
    pub prompt_air: bool,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            cart_stock: true,
            spare_titles: true,
            gentle: true,
            reuse_measured: true,
            prompt_air: true,
        }
    }
}

impl Tuning {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Schaltet, was für das ganze Programm gilt. Sofort und vor dem Öffnen des Pults, denn dort
    /// beginnen schon das Messen und, nach einem Neustart mitten in der Sendung, der Stream.
    pub fn apply_globals(&self) {
        woa_engine::pace::set_enabled(self.gentle);
        crate::process::set_prompt(self.prompt_air);
    }

    pub fn get(&self, s: Switch) -> bool {
        let mut copy = *self;
        *copy.get_mut(s)
    }

    pub fn get_mut(&mut self, s: Switch) -> &mut bool {
        match s {
            Switch::CartStock => &mut self.cart_stock,
            Switch::SpareTitles => &mut self.spare_titles,
            Switch::Gentle => &mut self.gentle,
            Switch::ReuseMeasured => &mut self.reuse_measured,
            Switch::PromptAir => &mut self.prompt_air,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eine Datei von heute (ohne Schalter) und eine mit unbekannten: Alles ist an.
    #[test]
    fn everything_is_on_unless_switched_off() {
        for text in ["{}", r#"{"spaeter": false}"#] {
            assert!(serde_json::from_str::<Tuning>(text).unwrap().is_default());
        }
        for s in Switch::ALL {
            let mut t = Tuning::default();
            *t.get_mut(s) = false;
            assert_eq!(
                Switch::ALL.map(|o| t.get(o)),
                Switch::ALL.map(|o| o != s),
                "{s:?}"
            );
            let back: Tuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
            assert_eq!(back, t);
        }
    }
}
