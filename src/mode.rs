#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    Paper,
    Glass,
    GlassInverted,
}

impl Mode {
    pub(crate) fn next(self) -> Self {
        match self {
            Mode::Paper => Mode::Glass,
            Mode::Glass => Mode::GlassInverted,
            Mode::GlassInverted => Mode::Paper,
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Mode::Paper => "paper",
            Mode::Glass => "glass",
            Mode::GlassInverted => "glass-inverted",
        }
    }
}

/// Glass modes treat the page as ink composited over white paper and remove the paper.
/// Inverted additionally flips lightness while keeping hue, for dark terminals.
pub(crate) fn apply_mode(rgba: &mut [u8], mode: Mode) {
    if mode == Mode::Paper {
        return;
    }
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        // Bare paper is most of a page.
        if *px == [255; 4] {
            *px = [0; 4];
            continue;
        }
        let (r, g, b) = (px[0] as u32, px[1] as u32, px[2] as u32);
        let min = r.min(g).min(b);
        let alpha = 255 - min;
        if alpha == 0 {
            *px = [0; 4];
            continue;
        }
        let mut ink = [r, g, b].map(|c| (c - min) * 255 / alpha);
        if mode == Mode::GlassInverted {
            let hi = ink[0].max(ink[1]).max(ink[2]);
            let lo = ink[0].min(ink[1]).min(ink[2]);
            ink = ink.map(|c| 255 - hi - lo + c);
        }
        *px = [ink[0] as u8, ink[1] as u8, ink[2] as u8, alpha as u8];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(px: [u8; 4], mode: Mode) -> [u8; 4] {
        let mut buf = px;
        apply_mode(&mut buf, mode);
        buf
    }

    #[test]
    fn paper_is_untouched() {
        assert_eq!(apply([12, 200, 99, 255], Mode::Paper), [12, 200, 99, 255]);
    }

    #[test]
    fn glass_removes_white_paper() {
        assert_eq!(apply([255, 255, 255, 255], Mode::Glass), [0, 0, 0, 0]);
        assert_eq!(apply([255, 255, 255, 255], Mode::GlassInverted), [0, 0, 0, 0]);
    }

    #[test]
    fn glass_keeps_black_ink_opaque() {
        assert_eq!(apply([0, 0, 0, 255], Mode::Glass), [0, 0, 0, 255]);
        assert_eq!(apply([0, 0, 0, 255], Mode::GlassInverted), [255, 255, 255, 255]);
    }

    #[test]
    fn gray_becomes_partly_transparent_ink() {
        assert_eq!(apply([128, 128, 128, 255], Mode::Glass), [0, 0, 0, 127]);
        assert_eq!(apply([128, 128, 128, 255], Mode::GlassInverted), [255, 255, 255, 127]);
    }

    #[test]
    fn inverted_keeps_hue() {
        assert_eq!(apply([255, 0, 0, 255], Mode::GlassInverted), [255, 0, 0, 255]);
        assert_eq!(apply([0, 0, 128, 255], Mode::GlassInverted), [127, 127, 255, 255]);
    }

    #[test]
    fn transparent_padding_is_skipped() {
        assert_eq!(apply([7, 7, 7, 0], Mode::GlassInverted), [7, 7, 7, 0]);
    }
}
