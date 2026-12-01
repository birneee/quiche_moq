//! Pacing by buffer level, for a player that presents media on a clock of its own and has no timestamps to go
//! by (fMP4 output in `moq_cli`, `AudioContext` scheduling in `moq_web`): it multiplies the duration its clock
//! advances by a factor of a few percent. A large backlog plays a little faster, draining it before it turns into
//! latency; a starved buffer plays a little slower, so playback doesn't outrun what arrives.

/// One step of the curve: `factor` applies when the buffer level is greater than `above`. A curve needs a band with
/// `above: f32::NEG_INFINITY` to have a factor for every level; without one, levels below the lowest band get 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    pub above: f32,
    /// of the duration: below 1 plays faster
    pub factor: f32,
}

/// A curve over any number of bands of buffer level.
#[derive(Debug, Clone, Copy)]
pub struct PacingThresholds<'a> {
    /// Bands in any order; the one with the highest `above` that `level`
    /// exceeds wins.
    pub bands: &'a [Band],
}

impl PacingThresholds<'_> {
    /// `moq_cli`'s original fd-write-backlog pacing. Buffer unit: number of
    /// complete objects already cached ahead of the one currently being
    /// written to the sink.
    pub const FRAGMENT_BACKLOG: PacingThresholds<'static> = PacingThresholds {
        bands: &[
            Band { above: 10.0, factor: 0.90 },
            Band { above: 4.0, factor: 0.95 },
            Band { above: 0.0, factor: 1.0 },
            Band { above: f32::NEG_INFINITY, factor: 1.05 },
        ],
    };

    /// The factor for `level`, 1 if it exceeds no band's `above`.
    pub fn factor_for(&self, level: f32) -> f32 {
        self.bands
            .iter()
            .filter(|b| level > b.above)
            .max_by(|a, b| a.above.total_cmp(&b.above))
            .map(|b| b.factor)
            .unwrap_or(1.0)
    }

    /// Scales `nominal`, a duration in any unit, by the factor for `level`.
    pub fn scale(&self, nominal: f32, level: f32) -> f32 {
        nominal * self.factor_for(level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_original_fragment_backlog_bands() {
        let t = PacingThresholds::FRAGMENT_BACKLOG;
        assert_eq!(t.factor_for(11.0), 0.90);
        assert_eq!(t.factor_for(5.0), 0.95);
        assert_eq!(t.factor_for(0.0), 1.05); // starved: 0 is not > 0.0
        assert_eq!(t.factor_for(2.0), 1.0);
        assert_eq!(t.factor_for(4.0), 1.0); // boundary: not > 4.0's own band, falls to the 0.0 band
        assert_eq!(t.factor_for(10.0), 0.95); // boundary: not > 10.0's own band, falls to the 4.0 band
    }

    #[test]
    fn negative_level_falls_to_floor_band() {
        let t = PacingThresholds::FRAGMENT_BACKLOG;
        assert_eq!(t.factor_for(-5.0), 1.05);
    }

    #[test]
    fn scale_applies_multiplier() {
        let t = PacingThresholds::FRAGMENT_BACKLOG;
        assert_eq!(t.scale(1000.0, 11.0), 900.0);
    }

    #[test]
    fn no_matching_band_defaults_to_neutral() {
        let t = PacingThresholds { bands: &[Band { above: 10.0, factor: 0.5 }] };
        assert_eq!(t.factor_for(1.0), 1.0);
    }

    #[test]
    fn supports_arbitrary_band_count() {
        let t = PacingThresholds {
            bands: &[
                Band { above: 20.0, factor: 0.80 },
                Band { above: 10.0, factor: 0.90 },
                Band { above: 4.0, factor: 0.95 },
                Band { above: f32::NEG_INFINITY, factor: 1.05 },
            ],
        };
        assert_eq!(t.factor_for(25.0), 0.80);
        assert_eq!(t.factor_for(15.0), 0.90);
        assert_eq!(t.factor_for(6.0), 0.95);
        assert_eq!(t.factor_for(1.0), 1.05);
    }
}