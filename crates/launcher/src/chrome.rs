//! Which part of the window a point is over, as Windows asks of a window that draws its own title
//! bar: the edges resize it and the bar's empty stretch moves it.

/// The title bar's regions, in logical pixels from the window's top left.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bar {
    pub height: f32,
    pub drag_from: f32,
    pub drag_to: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    /// The window's own content, buttons included.
    Client,
    /// Moves the window and opens the system menu on a right click.
    Caption,
    Edge(Edge),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Where `(x, y)` falls in a window `width` by `height`, all in physical pixels at `scale`.
/// `border` is how far in from each edge resizing reaches.
pub fn region(
    bar: Bar,
    (x, y): (f32, f32),
    (width, height): (f32, f32),
    scale: f32,
    border: f32,
) -> Region {
    let left = x < border;
    let right = x >= width - border;
    let top = y < border;
    let bottom = y >= height - border;
    let edge = match (top, bottom, left, right) {
        (true, _, true, _) => Some(Edge::TopLeft),
        (true, _, _, true) => Some(Edge::TopRight),
        (_, true, true, _) => Some(Edge::BottomLeft),
        (_, true, _, true) => Some(Edge::BottomRight),
        (true, ..) => Some(Edge::Top),
        (_, true, ..) => Some(Edge::Bottom),
        (_, _, true, _) => Some(Edge::Left),
        (_, _, _, true) => Some(Edge::Right),
        _ => None,
    };
    if let Some(edge) = edge {
        return Region::Edge(edge);
    }
    let (x, y) = (x / scale, y / scale);
    if y >= bar.height {
        return Region::Client;
    }
    if x >= bar.drag_from && x < bar.drag_to {
        return Region::Caption;
    }
    Region::Client
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: Bar = Bar {
        height: 40.0,
        drag_from: 44.0,
        drag_to: 400.0,
    };
    const SIZE: (f32, f32) = (crate::DEFAULT_WIDTH, crate::DEFAULT_HEIGHT);

    #[test]
    fn the_bar_moves_the_window_between_its_buttons() {
        assert_eq!(region(BAR, (200.0, 20.0), SIZE, 1.0, 8.0), Region::Caption);
        // Back, the page's actions, minimise and close are the window's own buttons.
        assert_eq!(region(BAR, (20.0, 20.0), SIZE, 1.0, 8.0), Region::Client);
        assert_eq!(region(BAR, (420.0, 20.0), SIZE, 1.0, 8.0), Region::Client);
        assert_eq!(region(BAR, (510.0, 20.0), SIZE, 1.0, 8.0), Region::Client);
        assert_eq!(region(BAR, (200.0, 60.0), SIZE, 1.0, 8.0), Region::Client);
    }

    #[test]
    fn edges_resize() {
        assert_eq!(
            region(BAR, (2.0, 2.0), SIZE, 1.0, 8.0),
            Region::Edge(Edge::TopLeft)
        );
        assert_eq!(
            region(BAR, (SIZE.0 - 2.0, 300.0), SIZE, 1.0, 8.0),
            Region::Edge(Edge::Right)
        );
        assert_eq!(
            region(BAR, (200.0, 3.0), SIZE, 1.0, 8.0),
            Region::Edge(Edge::Top)
        );
        assert_eq!(
            region(BAR, (SIZE.0 - 1.0, SIZE.1 - 1.0), SIZE, 1.0, 8.0),
            Region::Edge(Edge::BottomRight)
        );
    }

    #[test]
    fn regions_scale_with_the_display() {
        let size = (SIZE.0 * 2.0, SIZE.1 * 2.0);
        assert_eq!(region(BAR, (400.0, 40.0), size, 2.0, 16.0), Region::Caption);
        assert_eq!(region(BAR, (400.0, 90.0), size, 2.0, 16.0), Region::Client);
        assert_eq!(
            region(BAR, (10.0, SIZE.1), size, 2.0, 16.0),
            Region::Edge(Edge::Left)
        );
    }
}
