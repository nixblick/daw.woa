//! Wie viel Ton WOA im Arbeitsspeicher hält, je nachdem, was der Rechner frei hat.
//!
//! Bis 0.42.79 galten für jeden Rechner dieselben festen Grenzen. Wer viel Speicher hat, soll
//! etwas davon haben: Carts anderer Sätze bleiben geladen, und mehrere Titel liegen schon bereit.
//! Es zählt der freie Speicher, nicht der eingebaute, sonst verdrängte der Vorrat den Ton, der
//! gerade spielt ([`crate::warm`]).

/// Vorräte für diesen Rechner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Budget {
    /// Obergrenze des Cart-Zwischenspeichers.
    pub cart_bytes: usize,
    /// So viele Titel nach dem nächsten liegen zusätzlich bereit (je rund 90 MB).
    pub spare_titles: usize,
}

impl Budget {
    /// Die festen Werte bis 0.42.79: nie weniger, auch auf kleinen Rechnern.
    pub const SMALL: Self = Self {
        cart_bytes: 768 << 20,
        spare_titles: 0,
    };
    /// Rund zwölf Stunden Ton, mehr als fünf Sätze voller Titel. In einer langen Sendung mit 206
    /// Wechseln des Cart-Satzes lud WOA sonst dieselben Carts immer wieder (31.12.2026: 1278-mal
    /// gelesen).
    const CART_MOST: usize = 16 << 30;
    /// So viel bleibt immer frei: für Titel, Betriebssystem und andere Programme.
    const RESERVE: usize = 4 << 30;

    /// `free_mb`: freier Speicher (`None`: unbekannt), `held`: was der Cart-Zwischenspeicher
    /// davon schon belegt. Es zählt mit, sonst schrumpfte die Grenze, sobald er sich füllt.
    pub fn for_free_mb(free_mb: Option<u64>, held: usize) -> Self {
        let Some(free_mb) = free_mb else {
            return Self::SMALL;
        };
        let free = usize::try_from(free_mb)
            .unwrap_or(0)
            .saturating_mul(1 << 20);
        Self {
            // Von dem, was über die Reserve hinausgeht, die Hälfte.
            cart_bytes: (free.saturating_add(held).saturating_sub(Self::RESERVE) / 2)
                .clamp(Self::SMALL.cart_bytes, Self::CART_MOST),
            spare_titles: match free_mb {
                0..6_000 => 0,
                6_000..12_000 => 2,
                _ => 4,
            },
        }
    }

    /// Ist genug Speicher da, um auch die Carts der anderen Sätze vorab zu laden?
    pub fn stocks_all_sets(&self) -> bool {
        self.cart_bytes > Self::SMALL.cart_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_machines_keep_the_old_limits() {
        for free in [None, Some(0), Some(500), Some(3_000)] {
            assert_eq!(Budget::for_free_mb(free, 0), Budget::SMALL, "{free:?}");
        }
    }

    #[test]
    fn big_machines_get_more_but_not_everything() {
        let b = Budget::for_free_mb(Some(8_192), 0);
        assert_eq!((b.cart_bytes, b.spare_titles), (2 << 30, 2));
        let b = Budget::for_free_mb(Some(200_000), 0);
        assert_eq!((b.cart_bytes, b.spare_titles), (16 << 30, 4));
        // Der Rechner aus der Silvester-Sendung: 32 GB, davon 24 frei.
        let b = Budget::for_free_mb(Some(24_576), 0);
        assert_eq!(b.cart_bytes, 10 << 30);
        assert!(b.stocks_all_sets() && !Budget::SMALL.stocks_all_sets());
    }

    /// Füllt sich der Zwischenspeicher, bleibt die Grenze stehen.
    #[test]
    fn the_cache_does_not_shrink_its_own_limit() {
        let empty = Budget::for_free_mb(Some(8_192), 0);
        let full = Budget::for_free_mb(Some(8_192 - 2_048), 2 << 30);
        assert_eq!(empty.cart_bytes, full.cart_bytes);
    }

    /// Mit viel Speicher liegen die Titel hinter dem nächsten bereit, einer nach dem anderen;
    /// ein langer Mix und ein ungemessener Titel nicht.
    #[test]
    fn spare_titles_are_loaded_one_after_the_other() {
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let mut show = crate::RadioShow::default();
        for i in 0..7 {
            let p = tmp.path().join(format!("{i}.wav"));
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::create(&p, spec).unwrap();
            for k in 0..48_000 {
                w.write_sample(if k % 100 < 50 { 9_000i16 } else { -9_000 })
                    .unwrap();
            }
            w.finalize().unwrap();
            let mut e = crate::show::PlaylistEntry::new(p);
            e.seconds = match i {
                3 => Some(3_600.0),
                4 => None,
                _ => Some(1.0),
            };
            show.playlist.push(e);
        }
        let (mut c, mut mixer) = crate::Controller::new(show, 48_000);
        c.set_budget(Budget {
            spare_titles: 4,
            ..Budget::SMALL
        });
        c.start();
        let (mut l, mut r) = (vec![0.0; 256], vec![0.0; 256]);
        c.pump();
        mixer.process(&mut l, &mut r);
        let until = Instant::now() + Duration::from_secs(60);
        let mut ready_after = Vec::new();
        for want in [2, 5] {
            c.spare_now();
            while !c.is_preloaded(want) {
                assert!(Instant::now() < until, "Titel {want} nie bereit");
                c.pump();
                std::thread::sleep(Duration::from_millis(2));
            }
            ready_after.push((2..7).filter(|&i| c.is_preloaded(i)).collect::<Vec<_>>());
        }
        assert_eq!(ready_after, [vec![2], vec![2, 5]]);
        // Knapp geworden: Der Vorrat geht zurück, der nächste Titel bleibt.
        c.set_budget(Budget::SMALL);
        assert!((0..7).filter(|&i| c.is_preloaded(i)).count() <= crate::preload::MAX_READY);
        assert!(c.is_preloaded(1), "der nächste Titel");
    }
}
