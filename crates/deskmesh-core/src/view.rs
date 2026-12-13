//! Watch windows as places the pointer can go: the picture of another
//! computer's screen works like that screen itself. Moving onto it hands the
//! keyboard and mouse to that computer at the matching spot, and leaving that
//! computer's screen on any side comes back just outside the picture.

use deskmesh_net::DeviceId;
use deskmesh_proto::Edge;

/// A rectangle in this computer's desktop coordinates: points on macOS,
/// physical pixels on Windows and X11, the same as its screens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// How far a point is from this rectangle, 0 inside it.
    fn distance_to(&self, (x, y): (f64, f64)) -> f64 {
        let dx = (self.x - x).max(x - (self.x + self.width)).max(0.0);
        let dy = (self.y - y).max(y - (self.y + self.height)).max(0.0);
        dx.hypot(dy)
    }
}

/// What a Watch window's picture shows of the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// One of its screens, by its place in the list it announced.
    Screen(u32),
    /// One of its windows, by the id it gave in its list of windows. Only for
    /// computers that speak [`deskmesh_proto::WINDOW_VIEW_PROTOCOL`].
    Window(u64),
}

/// One Watch window's picture, as the pointer sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewArea {
    /// The window's own number, which stays the same while it is open.
    pub id: u32,
    /// The computer whose screen or window it shows.
    pub peer: DeviceId,
    /// Which of that computer's screens or windows.
    pub shows: Shown,
    /// The part of the window the picture covers and that can be seen. Only
    /// the picture counts: the bars beside a picture that fits the window
    /// aren't that screen.
    pub area: Rect,
    /// Where the whole screen is drawn. Bigger than `area` when the picture
    /// fills the window or is shown at actual size and its edges are cut off.
    pub picture: Rect,
    /// The window as the system names it, to tell whether another window is
    /// in front of the picture. `None` where that can't be asked.
    pub window: Option<u64>,
}

impl ViewArea {
    /// Where a point of this computer's desktop is on the watched screen, as
    /// fractions of its width and height.
    pub(crate) fn fraction_at(&self, (x, y): (f64, f64)) -> (f64, f64) {
        let along = |at: f64, start: f64, size: f64| ((at - start) / size.max(1.0)).clamp(0.0, 1.0);
        (
            along(x, self.picture.x, self.picture.width),
            along(y, self.picture.y, self.picture.height),
        )
    }

    /// A movement of this computer's pointer, as fractions of the watched
    /// screen: the same distance over the picture as the hand moved.
    pub(crate) fn units_to_fraction(&self, dx: f64, dy: f64) -> (f64, f64) {
        (
            dx / self.picture.width.max(1.0),
            dy / self.picture.height.max(1.0),
        )
    }

    /// The other way round.
    pub(crate) fn fraction_to_units(&self, fx: f64, fy: f64) -> (f64, f64) {
        (fx * self.picture.width, fy * self.picture.height)
    }

    /// Where the pointer comes back after leaving the watched screen through
    /// `edge` at `position` along it, having gone `past` beyond it (a fraction
    /// of the screen): `margin` outside the visible picture, level with the
    /// spot it left, and as much further as it went past.
    pub(crate) fn way_back(&self, edge: Edge, position: f64, past: f64, margin: f64) -> (f64, f64) {
        let (area, picture) = (self.area, self.picture);
        let position = position.clamp(0.0, 1.0);
        // The spot along that side of the picture, kept to the part that shows.
        let along_x = (picture.x + position * picture.width)
            .clamp(area.x, area.x + (area.width - 1.0).max(0.0));
        let along_y = (picture.y + position * picture.height)
            .clamp(area.y, area.y + (area.height - 1.0).max(0.0));
        let (past_x, past_y) = self.fraction_to_units(past.max(0.0), past.max(0.0));
        let right = area.x + (area.width - 1.0).max(0.0);
        let bottom = area.y + (area.height - 1.0).max(0.0);
        match edge {
            Edge::Left => (area.x - margin - past_x, along_y),
            Edge::Right => (right + margin + past_x, along_y),
            Edge::Top => (along_x, area.y - margin - past_y),
            Edge::Bottom => (along_x, bottom + margin + past_y),
        }
    }

    pub(crate) fn center(&self) -> (f64, f64) {
        self.area.center()
    }

    pub(crate) fn distance_to(&self, at: (f64, f64)) -> f64 {
        self.area.distance_to(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letterboxed() -> ViewArea {
        // A 16:10 screen shown 800x500 with bars left and right.
        let picture = Rect {
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 500.0,
        };
        ViewArea {
            id: 1,
            peer: DeviceId::of_certificate(b"mac"),
            shows: Shown::Screen(0),
            area: picture,
            picture,
            window: None,
        }
    }

    #[test]
    fn a_point_on_the_picture_is_the_same_spot_on_the_screen() {
        let view = letterboxed();
        assert_eq!(view.fraction_at((100.0, 50.0)), (0.0, 0.0));
        assert_eq!(view.fraction_at((500.0, 300.0)), (0.5, 0.5));
        // The bars beside it don't count.
        assert!(!view.area.contains((99.0, 300.0)));
        assert!(!view.area.contains((900.0, 300.0)));
    }

    #[test]
    fn leaving_comes_back_just_outside_on_that_side() {
        let view = letterboxed();
        assert_eq!(view.way_back(Edge::Left, 0.5, 0.0, 3.0), (97.0, 300.0));
        assert_eq!(view.way_back(Edge::Right, 0.5, 0.0, 3.0), (902.0, 300.0));
        assert_eq!(view.way_back(Edge::Top, 0.25, 0.0, 3.0), (300.0, 47.0));
        assert_eq!(view.way_back(Edge::Bottom, 0.25, 0.0, 3.0), (300.0, 552.0));
        // What went past the edge carries on, at the picture's size.
        assert_eq!(view.way_back(Edge::Left, 0.5, 0.01, 3.0), (89.0, 300.0));
    }

    #[test]
    fn a_cut_off_picture_comes_back_along_the_part_that_shows() {
        let mut view = letterboxed();
        // Filled: the picture is taller than the window shows.
        view.picture = Rect {
            x: 100.0,
            y: -150.0,
            width: 800.0,
            height: 900.0,
        };
        let (_, y) = view.way_back(Edge::Left, 0.0, 0.0, 3.0);
        assert_eq!(y, 50.0);
        let (_, y) = view.way_back(Edge::Right, 1.0, 0.0, 3.0);
        assert_eq!(y, 549.0);
    }
}
