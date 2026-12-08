//! Where every computer sits, as one map that all of them share. Each computer
//! has a cell on a grid, and the computer beyond an edge is the nearest one in
//! that direction along the same row or column. Kept in `layout.toml` in the
//! config folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use deskmesh_net::DeviceId;
use deskmesh_proto::{Edge, LayoutPlace, PlaceDetail};
use serde::{Deserialize, Serialize};

/// Limits on a map from elsewhere. Far more than any desk needs, and small enough
/// that a bad map can't crash whatever works with it.
const MOST_COMPUTERS: usize = 64;
const FURTHEST_CELL: u32 = 1_000;
const HIGHEST_VERSION: u64 = u64::MAX / 2;
const LONGEST_NAME: usize = 128;
/// Furthest a screen can be slid, in millimetres, and the sizes a screen can be.
const FURTHEST_SLIDE: f64 = 5_000.0;
const SMALLEST_INCHES: f64 = 5.0;
const LARGEST_INCHES: f64 = 120.0;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Layout {
    /// Goes up with every change. The highest version is the current map.
    #[serde(default)]
    pub version: u64,
    #[serde(default, rename = "place")]
    pub places: Vec<Place>,
    /// Older versions kept only this computer's neighbors.
    #[serde(default, rename = "neighbor", skip_serializing)]
    neighbors: Vec<OldNeighbor>,
    /// The map was just taken from another computer, so the details that come
    /// right after it with the same version are its own, not a rival change.
    #[serde(skip)]
    details_due: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub device: DeviceId,
    pub name: String,
    pub col: i32,
    pub row: i32,
    /// How far the screen's middle sits right of its column's middle, in mm.
    #[serde(default)]
    pub x_mm: f64,
    /// How far the screen's middle sits below its row's middle, in mm.
    #[serde(default)]
    pub y_mm: f64,
    /// The screen's diagonal as someone picked it, for a computer that can't
    /// tell.
    #[serde(default)]
    pub inches: Option<f64>,
}

impl Place {
    fn at(device: DeviceId, name: &str, col: i32, row: i32) -> Self {
        Self {
            device,
            name: name.to_string(),
            col,
            row,
            x_mm: 0.0,
            y_mm: 0.0,
            inches: None,
        }
    }

    fn details_are_sane(&self) -> bool {
        self.x_mm.abs() <= FURTHEST_SLIDE
            && self.y_mm.abs() <= FURTHEST_SLIDE
            && self
                .inches
                .is_none_or(|inches| (SMALLEST_INCHES..=LARGEST_INCHES).contains(&inches))
    }
}

/// How a spot along one of this computer's edges lines up with the computer
/// beyond it: the spot there is `scale * position + offset`, both as 0.0..=1.0
/// along the edge. Worked out from both screens' real sizes and how they are
/// slid, so the pointer crosses at the same height it left, as it would
/// between two screens of one computer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reach {
    pub scale: f64,
    pub offset: f64,
}

impl Reach {
    /// End to end, as when nothing is known about the sizes.
    pub const STRETCHED: Self = Self {
        scale: 1.0,
        offset: 0.0,
    };

    /// Where `position` along this edge is on the other computer's edge. A spot
    /// past the end of that screen goes to its nearest end: the pointer is
    /// never held at an edge.
    pub fn across(self, position: f64) -> f64 {
        let there = self.scale * position + self.offset;
        if there.is_finite() {
            there.clamp(0.0, 1.0)
        } else {
            position
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OldNeighbor {
    edge: Edge,
    peer: DeviceId,
    #[serde(default)]
    changed_at: u64,
}

impl Layout {
    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join("layout.toml")
    }

    /// Loads the map, with this computer on it.
    pub fn load(path: &Path, me: DeviceId, name: &str) -> Result<Self, String> {
        let mut layout: Self = match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).map_err(|e| format!("{} is damaged: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.to_string()),
        };
        layout.bring_old_neighbors_over(me);
        if !layout.is_sane() {
            layout = Self::default();
        }
        layout.include(me, name);
        Ok(layout)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)
            .and_then(|()| std::fs::rename(&tmp, path))
            .map_err(|e| e.to_string())
    }

    fn bring_old_neighbors_over(&mut self, me: DeviceId) {
        let old = std::mem::take(&mut self.neighbors);
        if old.is_empty() || !self.places.is_empty() {
            return;
        }
        self.version = old.iter().map(|n| n.changed_at).max().unwrap_or(0);
        self.places.push(Place::at(me, "", 0, 0));
        for neighbor in old {
            let (col, row) = next_to((0, 0), neighbor.edge);
            self.places.push(Place::at(neighbor.peer, "", col, row));
        }
    }

    fn is_sane(&self) -> bool {
        self.version <= HIGHEST_VERSION
            && self.places.len() <= MOST_COMPUTERS
            && self.places.iter().all(|place| {
                place.col.unsigned_abs() <= FURTHEST_CELL
                    && place.row.unsigned_abs() <= FURTHEST_CELL
                    && place.name.len() <= LONGEST_NAME
                    && place.details_are_sane()
            })
    }

    pub fn place_of(&self, device: &DeviceId) -> Option<&Place> {
        self.places.iter().find(|place| place.device == *device)
    }

    /// Puts a computer that isn't on the map at the end of the top row, and
    /// updates the name of one that is. Returns whether the map changed for
    /// the other computers.
    pub fn include(&mut self, device: DeviceId, name: &str) -> bool {
        if let Some(place) = self.places.iter_mut().find(|p| p.device == device) {
            place.name = name.to_string();
            return false;
        }
        let row = self.places.iter().map(|p| p.row).min().unwrap_or(0);
        let col = self
            .places
            .iter()
            .filter(|p| p.row == row)
            .map(|p| p.col + 1)
            .max()
            .unwrap_or(0);
        self.places.push(Place::at(device, name, col, row));
        self.version += 1;
        true
    }

    /// Moves a computer to a cell. One already there takes the cell it left.
    pub fn move_to(&mut self, device: DeviceId, name: &str, col: i32, row: i32) {
        self.include(device, name);
        let from = self.place_of(&device).map(|p| (p.col, p.row));
        let Some(from) = from else { return };
        if from == (col, row) {
            return;
        }
        // A slide only means something in the row and column it was made in.
        for place in &mut self.places {
            if place.device == device {
                (place.col, place.row) = (col, row);
                (place.x_mm, place.y_mm) = (0.0, 0.0);
            } else if (place.col, place.row) == (col, row) {
                (place.col, place.row) = from;
                (place.x_mm, place.y_mm) = (0.0, 0.0);
            }
        }
        self.version += 1;
    }

    /// Slides a computer's screen along its row and column, in mm from the
    /// middle.
    pub fn slide(&mut self, device: &DeviceId, x_mm: f64, y_mm: f64) {
        let (x_mm, y_mm) = (
            x_mm.clamp(-FURTHEST_SLIDE, FURTHEST_SLIDE),
            y_mm.clamp(-FURTHEST_SLIDE, FURTHEST_SLIDE),
        );
        if !x_mm.is_finite() || !y_mm.is_finite() {
            return;
        }
        let Some(place) = self.places.iter_mut().find(|p| p.device == *device) else {
            return;
        };
        if (place.x_mm, place.y_mm) != (x_mm, y_mm) {
            (place.x_mm, place.y_mm) = (x_mm, y_mm);
            self.version += 1;
        }
    }

    /// Sets the screen size someone picked for a computer, or clears it.
    pub fn set_inches(&mut self, device: &DeviceId, inches: Option<f64>) {
        let inches = inches.filter(|i| (SMALLEST_INCHES..=LARGEST_INCHES).contains(i));
        let Some(place) = self.places.iter_mut().find(|p| p.device == *device) else {
            return;
        };
        if place.inches != inches {
            place.inches = inches;
            self.version += 1;
        }
    }

    /// Moves `peer` right beside `me`.
    pub fn set_beside(&mut self, me: DeviceId, edge: Edge, peer: DeviceId, name: &str) {
        if let Some(mine) = self.place_of(&me) {
            let (col, row) = next_to((mine.col, mine.row), edge);
            self.move_to(peer, name, col, row);
        }
    }

    /// Takes a computer off the map. Returns whether it was on it.
    pub fn remove(&mut self, device: &DeviceId) -> bool {
        let before = self.places.len();
        self.places.retain(|place| place.device != *device);
        let removed = self.places.len() != before;
        if removed {
            self.version += 1;
        }
        removed
    }

    /// Takes on another computer's map if it is newer. Maps of the same version
    /// made at the same moment are told apart by their content, so that every
    /// computer settles on the same one. Returns whether anything changed.
    pub fn adopt(&mut self, version: u64, places: &[LayoutPlace]) -> bool {
        let incoming: Vec<Place> = places
            .iter()
            .filter_map(|place| {
                let device = DeviceId::try_from(place.device.clone()).ok()?;
                // An older version doesn't send these, so they stay as they were
                // until the details arrive.
                let mut new = Place::at(device, &place.name, place.col, place.row);
                if let Some(old) = self.place_of(&device) {
                    (new.x_mm, new.y_mm, new.inches) = (old.x_mm, old.y_mm, old.inches);
                }
                Some(new)
            })
            .collect();
        let map = Self {
            version,
            places: incoming,
            neighbors: Vec::new(),
            details_due: true,
        };
        if !map.is_sane()
            || (map.version, sort_key(&map.places)) <= (self.version, sort_key(&self.places))
        {
            return false;
        }
        *self = map;
        true
    }

    /// The slides and picked sizes, as they go to other computers right after
    /// the map.
    pub fn details_to_wire(&self) -> Vec<PlaceDetail> {
        self.places
            .iter()
            .map(|place| PlaceDetail {
                device: place.device.to_hex(),
                x_mm: place.x_mm as f32,
                y_mm: place.y_mm as f32,
                inches: place.inches.unwrap_or(0.0) as f32,
            })
            .collect()
    }

    /// Takes on the details sent with a map of this version. Right after taking
    /// that map they are simply its own; otherwise two computers changed
    /// details at the same moment, and every computer settles on the same one.
    /// Returns whether anything changed.
    pub fn adopt_details(&mut self, version: u64, details: &[PlaceDetail]) -> bool {
        if version != self.version {
            return false;
        }
        let mut changed = self.clone();
        for place in &mut changed.places {
            let hex = place.device.to_hex();
            let detail = details.iter().find(|d| d.device == hex);
            (place.x_mm, place.y_mm, place.inches) = detail.map_or((0.0, 0.0, None), |d| {
                let inches = f64::from(d.inches);
                (
                    f64::from(d.x_mm),
                    f64::from(d.y_mm),
                    (inches > 0.0).then_some(inches),
                )
            });
        }
        if !changed.is_sane() || changed.places == self.places {
            self.details_due = false;
            return false;
        }
        if !self.details_due && detail_key(&changed.places) <= detail_key(&self.places) {
            return false;
        }
        changed.details_due = false;
        *self = changed;
        true
    }

    /// For each edge of `me` with a computer beyond it, where the pointer lands
    /// there. `sizes` is each computer's desktop in mm, width and height; an
    /// edge to a computer of unknown size stretches end to end, as before.
    pub fn reaches(
        &self,
        me: &DeviceId,
        edges: &HashMap<Edge, DeviceId>,
        sizes: &HashMap<DeviceId, (f64, f64)>,
    ) -> HashMap<Edge, Reach> {
        let mut reaches = HashMap::new();
        let (Some(mine), Some(my_size)) = (self.place_of(me), sizes.get(me)) else {
            return reaches;
        };
        for (edge, other) in edges {
            let (Some(theirs), Some(their_size)) = (self.place_of(other), sizes.get(other)) else {
                continue;
            };
            let ((here, slide_here), (there, slide_there)) = match edge {
                Edge::Left | Edge::Right => ((my_size.1, mine.y_mm), (their_size.1, theirs.y_mm)),
                Edge::Top | Edge::Bottom => ((my_size.0, mine.x_mm), (their_size.0, theirs.x_mm)),
            };
            if !(here > 0.0 && there > 0.0) {
                continue;
            }
            // Both measured from the middle of the row or column, in mm.
            let start_here = slide_here - here / 2.0;
            let start_there = slide_there - there / 2.0;
            reaches.insert(
                *edge,
                Reach {
                    scale: here / there,
                    offset: (start_here - start_there) / there,
                },
            );
        }
        reaches
    }

    /// The map as it goes to other computers.
    pub fn to_wire(&self) -> Vec<LayoutPlace> {
        self.places
            .iter()
            .map(|place| LayoutPlace {
                device: place.device.to_hex(),
                name: place.name.clone(),
                col: place.col,
                row: place.row,
            })
            .collect()
    }

    /// Which computer is beyond each edge of `me`.
    pub fn edges(&self, me: &DeviceId) -> HashMap<Edge, DeviceId> {
        self.nearest_edges(me, |_| true)
    }

    /// Which computer the pointer reaches past each edge of `me`, going straight
    /// past any that aren't connected.
    pub fn edges_among(&self, me: &DeviceId, connected: &[DeviceId]) -> HashMap<Edge, DeviceId> {
        self.nearest_edges(me, |device| connected.contains(device))
    }

    fn nearest_edges(
        &self,
        me: &DeviceId,
        usable: impl Fn(&DeviceId) -> bool,
    ) -> HashMap<Edge, DeviceId> {
        let Some(mine) = self.place_of(me) else {
            return HashMap::new();
        };
        let mut nearest: HashMap<Edge, (i32, DeviceId)> = HashMap::new();
        for other in self.places.iter().filter(|p| usable(&p.device)) {
            let found = match (other.col - mine.col, other.row - mine.row) {
                (dx, 0) if dx < 0 => (Edge::Left, -dx),
                (dx, 0) if dx > 0 => (Edge::Right, dx),
                (0, dy) if dy < 0 => (Edge::Top, -dy),
                (0, dy) if dy > 0 => (Edge::Bottom, dy),
                _ => continue,
            };
            let best = nearest.entry(found.0).or_insert((found.1, other.device));
            if found.1 < best.0 {
                *best = (found.1, other.device);
            }
        }
        nearest
            .into_iter()
            .map(|(edge, (_, device))| (edge, device))
            .collect()
    }
}

fn next_to((col, row): (i32, i32), edge: Edge) -> (i32, i32) {
    match edge {
        Edge::Left => (col - 1, row),
        Edge::Right => (col + 1, row),
        Edge::Top => (col, row - 1),
        Edge::Bottom => (col, row + 1),
    }
}

fn detail_key(places: &[Place]) -> Vec<(DeviceId, i64, i64, i64)> {
    let tenths = |mm: f64| (mm * 10.0).round() as i64;
    let mut key: Vec<_> = places
        .iter()
        .map(|p| {
            (
                p.device,
                tenths(p.x_mm),
                tenths(p.y_mm),
                tenths(p.inches.unwrap_or(0.0)),
            )
        })
        .collect();
    key.sort_unstable();
    key
}

fn sort_key(places: &[Place]) -> Vec<(DeviceId, i32, i32)> {
    let mut key: Vec<_> = places.iter().map(|p| (p.device, p.col, p.row)).collect();
    key.sort_unstable();
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> DeviceId {
        DeviceId::of_certificate(name.as_bytes())
    }

    fn row_of_three() -> Layout {
        let mut layout = Layout::default();
        layout.include(id("laptop"), "laptop");
        layout.include(id("desktop"), "desktop");
        layout.include(id("mac"), "mac");
        layout
    }

    #[test]
    fn computers_join_along_the_top_row() {
        let layout = row_of_three();
        let cols: Vec<_> = layout.places.iter().map(|p| (p.col, p.row)).collect();
        assert_eq!(cols, [(0, 0), (1, 0), (2, 0)]);
    }

    #[test]
    fn each_computer_only_has_its_real_neighbors() {
        let layout = row_of_three();
        let laptop = layout.edges(&id("laptop"));
        assert_eq!(laptop.len(), 1);
        assert_eq!(laptop[&Edge::Right], id("desktop"));
        let desktop = layout.edges(&id("desktop"));
        assert_eq!(desktop[&Edge::Left], id("laptop"));
        assert_eq!(desktop[&Edge::Right], id("mac"));
        let mac = layout.edges(&id("mac"));
        assert_eq!(mac.len(), 1);
        assert_eq!(mac[&Edge::Left], id("desktop"));
    }

    #[test]
    fn an_offline_computer_in_the_row_is_passed_over() {
        let layout = row_of_three();
        let edges = layout.edges_among(&id("laptop"), &[id("mac")]);
        assert_eq!(edges[&Edge::Right], id("mac"));
        assert!(layout.edges_among(&id("laptop"), &[]).is_empty());
    }

    #[test]
    fn a_gap_in_a_row_still_leads_to_the_next_computer() {
        let mut layout = row_of_three();
        layout.move_to(id("mac"), "mac", 5, 0);
        assert_eq!(layout.edges(&id("desktop"))[&Edge::Right], id("mac"));
        assert_eq!(layout.edges(&id("mac"))[&Edge::Left], id("desktop"));
    }

    #[test]
    fn moving_onto_a_computer_swaps_the_two() {
        let mut layout = row_of_three();
        layout.move_to(id("mac"), "mac", 0, 0);
        let laptop = layout.place_of(&id("laptop")).unwrap();
        assert_eq!((laptop.col, laptop.row), (2, 0));
        let mac = layout.place_of(&id("mac")).unwrap();
        assert_eq!((mac.col, mac.row), (0, 0));
    }

    #[test]
    fn computers_above_and_below_are_neighbors_too() {
        let mut layout = row_of_three();
        layout.set_beside(id("desktop"), Edge::Bottom, id("mac"), "mac");
        assert_eq!(layout.edges(&id("desktop"))[&Edge::Bottom], id("mac"));
        assert_eq!(layout.edges(&id("mac"))[&Edge::Top], id("desktop"));
        assert_eq!(layout.edges(&id("mac")).len(), 1);
    }

    #[test]
    fn the_highest_version_wins_on_every_computer() {
        let mut here = row_of_three();
        let mut there = row_of_three();
        here.move_to(id("mac"), "mac", 0, 1);
        assert!(there.adopt(here.version, &here.to_wire()));
        assert_eq!(there.place_of(&id("mac")), here.place_of(&id("mac")));
        assert!(
            !there.adopt(here.version, &here.to_wire()),
            "already has it"
        );
        let old = row_of_three();
        assert!(!there.adopt(old.version, &old.to_wire()), "older");
    }

    #[test]
    fn two_changes_at_the_same_version_settle_on_the_same_map() {
        let mut one = row_of_three();
        let mut two = row_of_three();
        one.move_to(id("mac"), "mac", 0, 1);
        two.move_to(id("mac"), "mac", 0, 2);
        let (wire_one, wire_two) = (one.to_wire(), two.to_wire());
        let version = one.version;
        let first = one.adopt(version, &wire_two);
        let second = two.adopt(version, &wire_one);
        assert_ne!(first, second, "exactly one of them gives way");
        assert_eq!(sort_key(&one.places), sort_key(&two.places));
    }

    #[test]
    fn a_bad_map_from_elsewhere_is_refused() {
        let good = row_of_three();
        let bad = |col, row, version, name: &str| {
            let mut layout = good.clone();
            let mut wire = layout.to_wire();
            wire[0].col = col;
            wire[0].row = row;
            wire[0].name = name.to_string();
            layout.version = 0;
            layout.places.clear();
            layout.adopt(version, &wire)
        };
        assert!(bad(5, 5, 50, "fine"), "an ordinary map is taken");
        assert!(!bad(i32::MAX, 0, 50, "x"), "far away");
        assert!(!bad(0, i32::MIN, 50, "x"), "i32::MIN has no absolute value");
        assert!(!bad(0, 0, u64::MAX, "x"), "a version that could wrap");
        assert!(!bad(0, 0, 50, &"x".repeat(5_000)), "a huge name");
    }

    #[test]
    fn a_map_with_too_many_computers_is_refused() {
        let mut layout = Layout::default();
        let places: Vec<LayoutPlace> = (0..=MOST_COMPUTERS as u32)
            .map(|n| LayoutPlace {
                device: DeviceId::of_certificate(&n.to_be_bytes()).to_hex(),
                name: String::new(),
                col: n as i32,
                row: 0,
            })
            .collect();
        assert!(!layout.adopt(10, &places));
    }

    #[test]
    fn a_damaged_map_on_disk_starts_again() {
        let me = id("me");
        let dir = std::env::temp_dir().join(format!("deskmesh-layout3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = Layout::path_in(&dir);
        let text = format!(
            "version = 5\n\n[[place]]\ndevice = \"{}\"\nname = \"x\"\ncol = 2000000000\nrow = 0\n",
            id("other").to_hex()
        );
        std::fs::write(&path, text).unwrap();
        let layout = Layout::load(&path, me, "me").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(layout.places.len(), 1);
        assert_eq!(layout.place_of(&me).unwrap().col, 0);
    }

    #[test]
    fn taking_a_computer_off_the_map_counts_as_a_change() {
        let mut layout = row_of_three();
        let version = layout.version;
        assert!(layout.remove(&id("mac")));
        assert!(layout.version > version);
        assert!(!layout.remove(&id("mac")));
    }

    #[test]
    fn a_layout_from_an_older_version_still_loads() {
        let me = id("me");
        let text = format!(
            "[[neighbor]]\nedge = \"Right\"\npeer = \"{}\"\nchanged_at = 100\n\n\
             [[neighbor]]\nedge = \"Top\"\npeer = \"{}\"\n",
            id("pc").to_hex(),
            id("mac").to_hex()
        );
        let dir = std::env::temp_dir().join(format!("deskmesh-layout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = Layout::path_in(&dir);
        std::fs::write(&path, text).unwrap();
        let layout = Layout::load(&path, me, "me").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(layout.version, 100);
        assert_eq!(layout.edges(&me)[&Edge::Right], id("pc"));
        assert_eq!(layout.edges(&me)[&Edge::Top], id("mac"));
        assert_eq!(layout.place_of(&me).unwrap().name, "me");
    }

    #[test]
    fn screens_of_the_same_size_side_by_side_line_up_exactly() {
        let layout = row_of_three();
        let sizes = HashMap::from([
            (id("laptop"), (300.0, 190.0)),
            (id("desktop"), (300.0, 190.0)),
        ]);
        let reach =
            layout.reaches(&id("laptop"), &layout.edges(&id("laptop")), &sizes)[&Edge::Right];
        assert!((reach.across(0.25) - 0.25).abs() < 1e-9);
    }

    #[test]
    fn a_small_screen_beside_a_big_one_crosses_at_the_same_height() {
        let mut layout = row_of_three();
        // A 14 in laptop (190 mm tall) beside a 27 in screen (336 mm tall),
        // middles level.
        let sizes = HashMap::from([
            (id("laptop"), (310.0, 190.0)),
            (id("desktop"), (597.0, 336.0)),
        ]);
        let edges = layout.edges(&id("laptop"));
        let out = layout.reaches(&id("laptop"), &edges, &sizes)[&Edge::Right];
        // The laptop's top is 73 mm below the big screen's top.
        assert!((out.across(0.0) - 73.0 / 336.0).abs() < 1e-9);
        assert!((out.across(1.0) - 263.0 / 336.0).abs() < 1e-9);
        let back =
            layout.reaches(&id("desktop"), &layout.edges(&id("desktop")), &sizes)[&Edge::Left];
        assert!(
            (back.across(out.across(0.4)) - 0.4).abs() < 1e-9,
            "and back"
        );
        assert_eq!(back.across(0.0), 0.0, "above the laptop goes to its top");
        // Bottoms lined up instead: the laptop slid down by half the difference.
        layout.slide(&id("laptop"), 0.0, 73.0);
        let out = layout.reaches(&id("laptop"), &edges, &sizes)[&Edge::Right];
        assert!((out.across(1.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn an_unknown_size_stretches_end_to_end() {
        let layout = row_of_three();
        let sizes = HashMap::from([(id("laptop"), (310.0, 190.0))]);
        assert!(
            layout
                .reaches(&id("laptop"), &layout.edges(&id("laptop")), &sizes)
                .is_empty()
        );
    }

    #[test]
    fn slides_and_sizes_reach_every_computer() {
        let mut here = row_of_three();
        let mut there = row_of_three();
        here.slide(&id("mac"), 0.0, 40.0);
        here.set_inches(&id("laptop"), Some(14.0));
        assert!(there.adopt(here.version, &here.to_wire()));
        assert!(there.adopt_details(here.version, &here.details_to_wire()));
        assert_eq!(there.places, here.places);
        assert!(!there.adopt_details(here.version, &here.details_to_wire()));
    }

    #[test]
    fn a_map_from_an_older_version_keeps_the_slides() {
        let mut here = row_of_three();
        here.slide(&id("mac"), 0.0, 40.0);
        let mut older = row_of_three();
        older.version = here.version + 1;
        older.move_to(id("mac"), "mac", 0, 1);
        assert!(here.adopt(older.version, &older.to_wire()));
        assert_eq!(here.place_of(&id("mac")).unwrap().y_mm, 40.0);
    }

    #[test]
    fn two_slides_at_the_same_moment_settle_on_the_same_one() {
        let mut one = row_of_three();
        let mut two = row_of_three();
        one.slide(&id("mac"), 0.0, 10.0);
        two.slide(&id("mac"), 0.0, -10.0);
        let (from_one, from_two) = (one.details_to_wire(), two.details_to_wire());
        let first = one.adopt_details(two.version, &from_two);
        let second = two.adopt_details(one.version, &from_one);
        assert_ne!(first, second, "exactly one of them gives way");
        assert_eq!(one.places, two.places);
    }

    #[test]
    fn a_bad_slide_or_size_is_refused() {
        let mut layout = row_of_three();
        let mut details = layout.details_to_wire();
        details[0].inches = 900.0;
        assert!(!layout.adopt_details(layout.version, &details));
        let mut details = layout.details_to_wire();
        details[0].y_mm = f32::NAN;
        assert!(!layout.adopt_details(layout.version, &details));
        layout.set_inches(&id("mac"), Some(2.0));
        assert_eq!(layout.place_of(&id("mac")).unwrap().inches, None);
    }

    #[test]
    fn a_saved_map_loads_the_same() {
        let layout = row_of_three();
        let dir = std::env::temp_dir().join(format!("deskmesh-layout2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = Layout::path_in(&dir);
        layout.save(&path).unwrap();
        let again = Layout::load(&path, id("laptop"), "laptop").unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(again.version, layout.version);
        assert_eq!(again.places, layout.places);
    }
}
