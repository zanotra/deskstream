//! Where the video sits in the window, and turning window positions into the protocol's
//! normalized pointer coordinates.

use macstream_proto::input::POINTER_MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn right(&self) -> i32 {
        self.left + self.width
    }

    pub fn bottom(&self) -> i32 {
        self.top + self.height
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right() && y >= self.top && y < self.bottom()
    }
}

/// The largest rectangle of the video's aspect ratio that fits the window, centered, with black
/// bars on the remaining sides.
pub fn letterbox(
    window_width: u32,
    window_height: u32,
    video_width: u32,
    video_height: u32,
) -> Rect {
    if window_width == 0 || window_height == 0 || video_width == 0 || video_height == 0 {
        return Rect::default();
    }
    let (ww, wh) = (u64::from(window_width), u64::from(window_height));
    let (vw, vh) = (u64::from(video_width), u64::from(video_height));
    // Compare aspect ratios by cross-multiplying, so equal ratios fill exactly.
    let (width, height) = if ww * vh > wh * vw {
        ((wh * vw / vh).max(1), wh)
    } else {
        (ww, (ww * vh / vw).max(1))
    };
    Rect {
        left: ((ww - width) / 2) as i32,
        top: ((wh - height) / 2) as i32,
        width: width as i32,
        height: height as i32,
    }
}

/// Maps a window position to `0..=POINTER_MAX` on each axis across `video`, clamping positions
/// outside it to its edge.
pub fn normalize(video: Rect, x: i32, y: i32) -> (u16, u16) {
    fn axis(position: i32, start: i32, length: i32) -> u16 {
        if length <= 1 {
            return 0;
        }
        let offset = i64::from((position - start).clamp(0, length - 1));
        (offset * i64::from(POINTER_MAX) / i64::from(length - 1)) as u16
    }
    (
        axis(x, video.left, video.width),
        axis(y, video.top, video.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_aspect_fills_the_window() {
        assert_eq!(
            letterbox(1920, 1080, 2560, 1440),
            Rect {
                left: 0,
                top: 0,
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn wider_window_gets_side_bars() {
        assert_eq!(
            letterbox(3440, 1440, 2560, 1440),
            Rect {
                left: 440,
                top: 0,
                width: 2560,
                height: 1440
            }
        );
    }

    #[test]
    fn taller_window_gets_top_and_bottom_bars() {
        assert_eq!(
            letterbox(1920, 1200, 1920, 1080),
            Rect {
                left: 0,
                top: 60,
                width: 1920,
                height: 1080
            }
        );
    }

    #[test]
    fn empty_sizes_give_an_empty_rect() {
        assert_eq!(letterbox(0, 1080, 1920, 1080), Rect::default());
        assert_eq!(letterbox(1920, 1080, 0, 0), Rect::default());
    }

    #[test]
    fn positions_normalize_and_clamp() {
        let video = Rect {
            left: 100,
            top: 50,
            width: 1001,
            height: 501,
        };
        assert_eq!(normalize(video, 100, 50), (0, 0));
        assert_eq!(normalize(video, 1100, 550), (POINTER_MAX, POINTER_MAX));
        assert_eq!(normalize(video, 600, 300), (32767, 32767));
        assert_eq!(normalize(video, -20, 9000), (0, POINTER_MAX));
        assert_eq!(normalize(Rect::default(), 5, 5), (0, 0));
    }
}
