//! Display reduction shared by the dock and the native seekbar fixture.

pub(crate) const DISPLAY_BINS: usize = 128;

pub(crate) fn timeline_levels(bins: &[u8]) -> Vec<f32> {
    let count = bins.len().min(DISPLAY_BINS);
    (0..count)
        .map(|i| {
            let start = i * bins.len() / count;
            let end = (i + 1) * bins.len() / count;
            let slice = &bins[start..end];
            // Every slice is nonempty. Singletons pass through unchanged.
            // Round (7 * mean + max) / 8 half up, without rounding the mean first.
            let n = slice.len();
            let sum: usize = slice.iter().map(|&level| usize::from(level)).sum();
            let max = usize::from(*slice.iter().max().unwrap());
            let level = (7 * sum + n * max + 4 * n) / (8 * n);
            level as f32 / 255.0
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_envelopes_keep_the_server_levels() {
        assert!(timeline_levels(&[]).is_empty());
        assert_eq!(timeline_levels(&[255, 0]), [1.0, 0.0]);
        let bins: Vec<u8> = (0..128).collect();
        let expected: Vec<f32> = bins.iter().map(|&b| f32::from(b) / 255.0).collect();
        assert_eq!(timeline_levels(&bins), expected);
    }

    #[test]
    fn equal_transients_do_not_flatten_quiet_and_loud_sections() {
        let mut bins = [0; 2048];
        bins[..15].fill(32);
        bins[15] = 255;
        bins[16..31].fill(160);
        bins[31] = 255;
        bins[32] = 64; // 11.5 rounds up to 12.
        bins[48..64].fill(255);
        let levels = timeline_levels(&bins);
        assert_eq!(levels.len(), 128);
        assert_eq!(
            &levels[..4],
            &[72.0 / 255.0, 177.0 / 255.0, 12.0 / 255.0, 1.0]
        );
        assert!(levels[4..].iter().all(|&level| level == 0.0));
    }

    #[test]
    fn uneven_slices_keep_floor_boundaries_and_both_edges() {
        let mut bins = [0; 2047];
        bins[0] = 255;
        bins[15] = 255; // First bin of the second slice, not the last of the first.
        bins[1015] = 128;
        bins[2046] = 64;
        let levels = timeline_levels(&bins);
        assert_eq!(levels.len(), 128);
        assert_eq!(levels[0], 47.0 / 255.0);
        assert_eq!(levels[1], 46.0 / 255.0);
        assert_eq!(levels[63], 23.0 / 255.0);
        assert_eq!(levels[127], 12.0 / 255.0);
        assert_eq!(levels.iter().filter(|&&level| level != 0.0).count(), 4);
    }
}
