//! The checks a model has to pass: IDs, outlines, overlaps, references, underlay paths.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
};

use serde::Serialize;

use crate::{geometry, Floor, Model, Point, State, SCHEMA};

/// Rooms may share more than their walls by this much (m²) before it counts as an overlap.
const OVERLAP_TOLERANCE: f64 = 0.05;
/// How far an opening's centre may be from a wall (m).
pub(crate) const OPENING_MAX_DISTANCE: f64 = 0.4;
/// How far apart one vertex ID may be on two floors (m).
const SAME_SPOT_TOLERANCE: f64 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Issue {
    pub severity: Severity,
    pub floor: Option<String>,
    /// The room, opening, vertex, edge key, section or underlay concerned.
    pub element: Option<String>,
    pub message: String,
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let severity = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        write!(f, "{severity}")?;
        if let Some(floor) = &self.floor {
            write!(f, ": floor {floor}")?;
        }
        if let Some(element) = &self.element {
            let sep = if self.floor.is_some() { " " } else { ": " };
            write!(f, "{sep}{element}")?;
        }
        write!(f, ": {}", self.message)
    }
}

/// Section, stack and vertex IDs.
pub(crate) fn is_id(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Floor IDs: lower-case letters and digits, so a room ID splits at its first `-`.
fn is_floor_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Why an underlay path may not be served from the model's directory, if it may not.
pub(crate) fn image_path_problem(path: &str) -> Option<&'static str> {
    let scheme = path.split_once(':').is_some_and(|(s, _)| {
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    if path.is_empty() {
        Some("is empty")
    } else if path.starts_with('/') || path.contains('\\') || scheme {
        Some("is not a relative path with '/' separators")
    } else if path.split('/').any(|part| part == "..") {
        Some("leaves the model's directory ('..')")
    } else {
        None
    }
}

#[derive(Default)]
struct Issues(Vec<Issue>);

impl Issues {
    fn add(
        &mut self,
        severity: Severity,
        floor: Option<&str>,
        element: Option<&str>,
        message: String,
    ) {
        self.0.push(Issue {
            severity,
            floor: floor.map(str::to_owned),
            element: element.map(str::to_owned),
            message,
        });
    }
    fn error(&mut self, floor: Option<&str>, element: Option<&str>, message: String) {
        self.add(Severity::Error, floor, element, message);
    }
    fn warning(&mut self, floor: Option<&str>, element: Option<&str>, message: String) {
        self.add(Severity::Warning, floor, element, message);
    }
}

pub fn validate(model: &Model) -> Vec<Issue> {
    let mut out = Issues::default();
    if model.schema != SCHEMA {
        out.error(
            None,
            None,
            format!("schema is {:?}, expected {SCHEMA:?}", model.schema),
        );
    }
    let mut sections = HashSet::new();
    for s in &model.sections {
        if !is_id(&s.id) {
            out.error(None, Some(&s.id), "malformed section ID".into());
        }
        if !sections.insert(s.id.as_str()) {
            out.error(None, Some(&s.id), "section ID used twice".into());
        }
    }
    let (mut floors, mut rooms, mut openings) = (HashSet::new(), HashSet::new(), HashSet::new());
    // The first floor each vertex ID appears on, and where.
    let mut spots: HashMap<&str, (&str, Point)> = HashMap::new();
    for f in &model.floors {
        let fid = Some(f.id.as_str());
        if !is_floor_id(&f.id) {
            out.error(
                fid,
                None,
                "floor IDs are lower-case letters and digits only".into(),
            );
        }
        if !floors.insert(f.id.as_str()) {
            out.error(fid, None, "floor ID used twice".into());
        }
        for u in &f.underlays {
            if let Some(problem) = image_path_problem(&u.image) {
                out.error(
                    fid,
                    Some(&u.id),
                    format!("underlay image {:?} {problem}", u.image),
                );
            }
        }
        for (v, &p) in &f.vertices {
            if !is_id(v) {
                out.error(fid, Some(v), "malformed vertex ID".into());
            }
            match spots.get(v.as_str()) {
                Some(&(other, q)) if geometry::distance(p, q) > SAME_SPOT_TOLERANCE => out.warning(
                    fid,
                    Some(v),
                    format!(
                        "{:.2} m away from the same vertex on floor {other} (same ID should mean the same spot)",
                        geometry::distance(p, q)
                    ),
                ),
                Some(_) => {}
                None => {
                    spots.insert(v, (&f.id, p));
                }
            }
        }
        check_rooms(&mut out, f, &sections, &mut rooms);
        check_edges(&mut out, f);
        for o in &f.openings {
            if o.id.is_empty() || o.id.chars().any(char::is_whitespace) {
                out.error(fid, Some(&o.id), "malformed opening ID".into());
            }
            if !openings.insert(o.id.as_str()) {
                out.error(fid, Some(&o.id), "opening ID used twice".into());
            }
            if !(o.width.is_finite() && o.width > 0.0) {
                out.error(
                    fid,
                    Some(&o.id),
                    format!("width {} is not positive", o.width),
                );
            }
            if let Some(into) = &o.into {
                if into != "outside" && !f.rooms.iter().any(|r| &r.id == into) {
                    out.error(
                        fid,
                        Some(&o.id),
                        format!("swings into {into}, which is no room of this floor"),
                    );
                }
            }
            let nearest = nearest_edge(f, o.at, false).map_or(f64::INFINITY, |(_, d)| d);
            if nearest > OPENING_MAX_DISTANCE {
                out.error(
                    fid,
                    Some(&o.id),
                    format!(
                        "{nearest:.2} m from the nearest wall (at most {OPENING_MAX_DISTANCE} m)"
                    ),
                );
            }
        }
    }
    for id in &model.retired {
        let in_use = rooms.contains(id.as_str())
            || openings.contains(id.as_str())
            || model.floors.iter().any(|f| f.vertices.contains_key(id));
        if in_use {
            out.error(None, Some(id), "retired, but still in use".into());
        }
    }
    out.0
}

fn check_rooms<'m>(
    out: &mut Issues,
    f: &'m Floor,
    sections: &HashSet<&str>,
    rooms: &mut HashSet<&'m str>,
) {
    let fid = Some(f.id.as_str());
    let mut stacks = HashSet::new();
    let mut numbers = HashSet::new();
    let mut shapes = Vec::new();
    for r in &f.rooms {
        let rid = Some(r.id.as_str());
        if !rooms.insert(r.id.as_str()) {
            out.error(fid, rid, "room ID used twice".into());
        }
        if !is_id(&r.stack) {
            out.error(fid, rid, format!("malformed stack {:?}", r.stack));
        } else if r.id != format!("{}-{}", f.id, r.stack) {
            out.error(fid, rid, format!("room ID should be {}-{}", f.id, r.stack));
        }
        if r.state != State::Removed && !stacks.insert(r.stack.as_str()) {
            out.error(fid, rid, format!("stack {} used by two rooms", r.stack));
        }
        match r.number.as_deref().map(str::trim) {
            Some("") => out.warning(fid, rid, "empty room number".into()),
            // two rooms with one number: a mistake as a rule, but a house may count so
            Some(number) if r.state != State::Removed && !numbers.insert(number) => {
                out.warning(fid, rid, format!("room number {number} used by two rooms"))
            }
            _ => {}
        }
        if let Some(section) = &r.section {
            if !sections.contains(section.as_str()) {
                out.warning(fid, rid, format!("section {section} is not declared"));
            }
        }
        if let Some(v) = r.outline.iter().find(|v| !f.vertices.contains_key(*v)) {
            out.error(fid, rid, format!("outline vertex {v} does not exist"));
            continue;
        }
        let distinct: HashSet<_> = r.outline.iter().collect();
        if r.outline.len() < 3 || distinct.len() != r.outline.len() {
            out.error(
                fid,
                rid,
                "outline needs at least 3 vertices, each once".into(),
            );
            continue;
        }
        let points: Vec<Point> = r.outline.iter().map(|v| f.vertices[v]).collect();
        if !geometry::is_simple(&points) {
            out.error(fid, rid, "outline intersects itself or has no area".into());
            continue;
        }
        if r.state != State::Removed {
            shapes.push((r, points));
        }
    }
    for (i, (a, pa)) in shapes.iter().enumerate() {
        for (b, pb) in &shapes[i + 1..] {
            let overlap = geometry::overlap_area(pa, pb);
            if overlap > OVERLAP_TOLERANCE {
                out.error(
                    fid,
                    Some(&a.id),
                    format!("overlaps {} by {overlap:.2} m²", b.id),
                );
            }
        }
    }
    let used: HashSet<&str> = f
        .rooms
        .iter()
        .flat_map(|r| r.outline.iter().map(String::as_str))
        .collect();
    for v in f.vertices.keys().filter(|v| !used.contains(v.as_str())) {
        out.warning(fid, Some(v), "vertex not used by any room".into());
    }
}

fn check_edges(out: &mut Issues, f: &Floor) {
    let Some(edges) = &f.edges else { return };
    let fid = Some(f.id.as_str());
    let live = edge_keys(f, true);
    for key in edges.keys() {
        let message = match key.split_once('|') {
            Some((a, b)) if is_id(a) && is_id(b) => {
                if a.encode_utf16().cmp(b.encode_utf16()).is_ge() {
                    "edge key not in ascending order"
                } else if !live.contains_key(key) {
                    "edge override for an edge no room has"
                } else {
                    continue;
                }
            }
            _ => "malformed edge key (expected two vertex IDs joined by '|')",
        };
        out.warning(fid, Some(key), message.into());
    }
}

/// `a|b` (a < b) of each room edge, with the rooms on it.
pub(crate) fn edge_keys(f: &Floor, with_removed: bool) -> BTreeMap<String, Vec<&str>> {
    let mut keys: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for r in f
        .rooms
        .iter()
        .filter(|r| with_removed || r.state != State::Removed)
    {
        let n = r.outline.len();
        for i in 0..n {
            let (a, b) = (&r.outline[i], &r.outline[(i + 1) % n]);
            if a != b {
                keys.entry(edge_key(a, b)).or_default().push(&r.id);
            }
        }
    }
    keys
}

pub(crate) fn edge_key(a: &str, b: &str) -> String {
    if a.encode_utf16().lt(b.encode_utf16()) {
        format!("{a}|{b}")
    } else {
        format!("{b}|{a}")
    }
}

/// Each room edge once, as `(a|b key, a, b)`, in the order of the rooms and their outlines.
pub(crate) fn edge_list(f: &Floor, with_removed: bool) -> Vec<(String, &str, &str)> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for r in f
        .rooms
        .iter()
        .filter(|r| with_removed || r.state != State::Removed)
    {
        let n = r.outline.len();
        for i in 0..n {
            let (a, b) = (r.outline[i].as_str(), r.outline[(i + 1) % n].as_str());
            let key = edge_key(a, b);
            if a != b && seen.insert(key.clone()) {
                list.push((key, a, b));
            }
        }
    }
    list
}

/// The key of the room edge nearest to `p` and its distance (the first one on a tie).
pub(crate) fn nearest_edge(f: &Floor, p: Point, with_removed: bool) -> Option<(String, f64)> {
    let mut best: Option<(String, f64)> = None;
    for (key, a, b) in edge_list(f, with_removed) {
        let (Some(&pa), Some(&pb)) = (f.vertices.get(a), f.vertices.get(b)) else {
            continue;
        };
        let d = geometry::point_segment_distance(p, pa, pb);
        if best.as_ref().is_none_or(|(_, bd)| d < *bd) {
            best = Some((key, d));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::small;

    fn messages(model: &Model) -> Vec<String> {
        validate(model).iter().map(ToString::to_string).collect()
    }

    fn has(model: &Model, needle: &str) -> bool {
        let all = messages(model);
        all.iter().any(|m| m.contains(needle)) || panic!("no {needle:?} in {all:#?}")
    }

    #[test]
    fn the_small_model_is_clean() {
        assert_eq!(messages(&small()), Vec::<String>::new());
    }

    #[test]
    fn ids_and_schema() {
        let mut m = small();
        m.schema = "x".into();
        m.floors[0].rooms[1].id = "0-a09".into();
        let window = m.floors[0].openings[0].clone();
        m.floors[0].openings.push(window);
        m.sections.push(m.sections[0].clone());
        assert!(has(&m, "error: schema is \"x\""));
        assert!(has(&m, "error: floor 0 0-a09: room ID should be 0-a02"));
        assert!(has(&m, "error: floor 0 0-o01: opening ID used twice"));
        assert!(has(&m, "error: a: section ID used twice"));
        m.floors[0].id = "e-g".into();
        assert!(has(&m, "error: floor e-g: floor IDs are lower-case"));
    }

    #[test]
    fn room_numbers_are_optional_and_a_number_twice_is_only_a_warning() {
        let mut m = small();
        m.floors[0].rooms[0].number = Some("1.01".into());
        m.floors[0].rooms[1].number = Some("1.01".into());
        assert!(has(
            &m,
            "warning: floor 0 0-a02: room number 1.01 used by two rooms"
        ));
        assert!(validate(&m).iter().all(|i| i.severity == Severity::Warning));
        m.floors[0].rooms[1].state = State::Removed;
        assert_eq!(messages(&m), Vec::<String>::new());
        m.floors[0].rooms[1].number = Some(" ".into());
        assert!(has(&m, "warning: floor 0 0-a02: empty room number"));
    }

    #[test]
    fn outlines() {
        let mut m = small();
        m.floors[0].rooms[0].outline = vec!["v1".into(), "v2".into(), "v9".into()];
        assert!(has(&m, "0-a01: outline vertex v9 does not exist"));
        m.floors[0].rooms[0].outline = vec!["v1".into(), "v2".into(), "v1".into()];
        assert!(has(&m, "0-a01: outline needs at least 3 vertices"));
        m.floors[0].rooms[0].outline = ["v1", "v5", "v2", "v4"].map(String::from).to_vec();
        assert!(has(&m, "0-a01: outline intersects itself"));
        m.floors[0].rooms[0].outline = ["v1", "v2", "v3"].map(String::from).to_vec();
        assert!(has(&m, "0-a01: outline intersects itself or has no area"));
    }

    #[test]
    fn overlaps_count_beyond_a_sliver() {
        let mut m = small();
        m.floors[0].rooms[1].outline[0] = "v7".into();
        m.floors[0].vertices.insert("v7".into(), [3.99, 0.0]);
        assert!(!messages(&m).iter().any(|s| s.contains("overlaps")));
        m.floors[0].vertices.insert("v7".into(), [3.0, 0.0]);
        assert!(has(&m, "error: floor 0 0-a01: overlaps 0-a02 by 1.50 m²"));
        m.floors[0].rooms[1].state = State::Removed;
        assert!(!messages(&m).iter().any(|s| s.contains("overlaps")));
    }

    #[test]
    fn references_and_paths() {
        let mut m = small();
        m.floors[0].vertices.insert("v7".into(), [9.0, 9.0]);
        m.floors[0].rooms[0].section = Some("z".into());
        let edges = m.floors[0].edges.as_mut().unwrap();
        for key in ["v2|v1", "v1|v3", "v1"] {
            edges.insert(key.into(), Default::default());
        }
        m.floors[0].openings[0].at = [2.0, -0.5];
        m.floors[0].underlays[0].image = "../scan.png".into();
        m.retired.push("v1".into());
        assert!(has(&m, "warning: floor 0 v7: vertex not used"));
        assert!(has(&m, "warning: floor 0 0-a01: section z is not declared"));
        assert!(has(
            &m,
            "warning: floor 0 v2|v1: edge key not in ascending order"
        ));
        assert!(has(
            &m,
            "warning: floor 0 v1|v3: edge override for an edge no room has"
        ));
        assert!(has(&m, "warning: floor 0 v1: malformed edge key"));
        assert!(has(
            &m,
            "error: floor 0 0-o01: 0.50 m from the nearest wall"
        ));
        assert!(has(
            &m,
            "error: floor 0 u: underlay image \"../scan.png\" leaves"
        ));
        assert!(has(&m, "error: v1: retired, but still in use"));
        for path in [
            "/srv/scan.png",
            "C:/scan.png",
            "data:image/png;base64,",
            "a\\b.png",
        ] {
            assert!(image_path_problem(path).is_some(), "{path}");
        }
        assert_eq!(image_path_problem("u/./scan..png"), None);
    }

    #[test]
    fn a_vertex_id_means_the_same_spot_on_every_floor() {
        let mut m = small();
        let mut upper = m.floors[0].clone();
        upper.id = "1".into();
        upper.level = 1;
        upper.openings.clear();
        for r in &mut upper.rooms {
            r.id = format!("1-{}", r.stack);
        }
        upper.vertices.insert("v6".into(), [8.0, 3.04]);
        m.floors.push(upper.clone());
        assert!(!messages(&m).iter().any(|s| s.contains("same spot")));
        m.floors[1].vertices.insert("v6".into(), [8.0, 3.2]);
        assert!(has(
            &m,
            "warning: floor 1 v6: 0.20 m away from the same vertex on floor 0"
        ));
    }
}
