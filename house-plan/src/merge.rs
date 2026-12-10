//! Merging rooms by stack, floor by floor, as the editor's merge does (`opMerge` in
//! plan-core.js): the first stack's room takes the joint outline and keeps its ID and fields.

use std::collections::{HashMap, HashSet};

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use crate::{
    geometry::{is_simple, project, signed_area},
    name_of, retire,
    validate::{edge_list, nearest_edge, OPENING_MAX_DISTANCE},
    Floor, HistoryEntry, Model, Point, Source, State,
};

#[derive(Clone, Debug, Default)]
pub struct MergeOptions {
    /// The first one's room is kept.
    pub stacks: Vec<String>,
    /// `None`: every floor.
    pub floors: Option<Vec<String>>,
    /// Set on the merged room.
    pub source: Option<Source>,
    /// The history entry's note.
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MergeReport {
    pub done: Vec<String>,
    /// Floor and why it was left as it was.
    pub skipped: Vec<(String, String)>,
    pub retired: Vec<String>,
    pub removed_openings: Vec<String>,
}

/// Merges on every floor where it works; records one history entry if any floor was done.
pub fn merge(model: &mut Model, opts: &MergeOptions, at: &str) -> Result<MergeReport> {
    let mut stacks: Vec<&str> = Vec::new();
    for s in &opts.stacks {
        if !stacks.contains(&s.as_str()) {
            stacks.push(s);
        }
    }
    ensure!(stacks.len() >= 2, "a merge needs at least two stacks");
    for id in opts.floors.iter().flatten() {
        ensure!(model.floors.iter().any(|f| &f.id == id), "no floor {id}");
    }
    let mut report = MergeReport::default();
    for i in 0..model.floors.len() {
        let f = &mut model.floors[i];
        if opts.floors.as_ref().is_some_and(|ids| !ids.contains(&f.id)) {
            continue;
        }
        match merge_floor(f, &stacks, opts.source) {
            Ok(merged) => {
                report.done.push(f.id.clone());
                // Retired as the editor does: rooms and openings, then vertices no floor has.
                let gone = merged.rooms.iter().chain(&merged.openings);
                retire(&mut model.retired, gone.cloned());
                let vertices: Vec<String> = merged
                    .vertices
                    .into_iter()
                    .filter(|v| !model.floors.iter().any(|f| f.vertices.contains_key(v)))
                    .collect();
                retire(&mut model.retired, vertices);
                report.retired.extend(merged.rooms);
                report.removed_openings.extend(merged.openings);
            }
            Err(reason) => report.skipped.push((f.id.clone(), reason)),
        }
    }
    if report.done.is_empty() {
        return Ok(report);
    }
    let mut args = json!({
        "stacks": stacks,
        "retired": report.retired,
        "removedOpenings": report.removed_openings,
        "skipped": report.skipped.iter().map(|(f, why)| json!({ "floor": f, "reason": why })).collect::<Vec<_>>(),
    });
    if let Some(source) = opts.source {
        args["source"] = Value::String(name_of(&source));
    }
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "merge".into(),
        floors: report.done.clone(),
        args,
        note: opts.note.clone(),
        extra: Default::default(),
    });
    Ok(report)
}

/// What a merge on one floor gave up.
struct Merged {
    rooms: Vec<String>,
    openings: Vec<String>,
    /// Dropped from this floor.
    vertices: Vec<String>,
}

fn merge_floor(f: &mut Floor, stacks: &[&str], source: Option<Source>) -> Result<Merged, String> {
    let mut idx = Vec::new();
    for s in stacks {
        let i = f
            .rooms
            .iter()
            .position(|r| r.stack == *s)
            .ok_or_else(|| format!("no room with stack {s}"))?;
        if f.rooms[i].state == State::Removed {
            return Err(format!("room {} is removed", f.rooms[i].id));
        }
        idx.push(i);
    }
    let points = |o: &[String]| -> Option<Vec<Point>> {
        o.iter().map(|v| f.vertices.get(v).copied()).collect()
    };
    let mut group: Vec<&str> = Vec::new();
    for v in idx.iter().flat_map(|&i| &f.rooms[i].outline) {
        if !group.contains(&v.as_str()) {
            group.push(v);
        }
    }
    let mut first_points = None;
    let mut outlines = Vec::new();
    for &i in &idx {
        let r = &f.rooms[i];
        let p = points(&r.outline)
            .filter(|p| is_simple(p))
            .ok_or_else(|| format!("room {} has an invalid outline", r.id))?;
        first_points.get_or_insert(p);
        let mut o = with_inserted(f, &r.outline, &group);
        if signed_area(&points(&o).expect("vertices exist")) < 0.0 {
            o.reverse();
        }
        outlines.push(o);
    }

    // Directed edges of all outlines (counter-clockwise); one used both ways is shared.
    let mut owner: HashMap<(&str, &str), usize> = HashMap::new();
    let mut order = Vec::new();
    for (ri, o) in outlines.iter().enumerate() {
        for i in 0..o.len() {
            let key = (o[i].as_str(), o[(i + 1) % o.len()].as_str());
            if owner.insert(key, ri).is_some() {
                return Err(format!(
                    "room {} overlaps another of them",
                    f.rooms[idx[ri]].id
                ));
            }
            order.push(key);
        }
    }
    let mut parent: Vec<usize> = (0..idx.len()).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut boundary = Vec::new();
    for &(a, b) in &order {
        match owner.get(&(b, a)) {
            Some(&other) => {
                let (x, y) = (find(&mut parent, owner[&(a, b)]), find(&mut parent, other));
                parent[x] = y;
            }
            None => boundary.push((a, b)),
        }
    }
    for (i, &room) in idx.iter().enumerate().skip(1) {
        if find(&mut parent, i) != find(&mut parent, 0) {
            return Err(format!(
                "room {} shares no wall with the others",
                f.rooms[room].id
            ));
        }
    }
    let mut next: HashMap<&str, &str> = HashMap::new();
    for &(a, b) in &boundary {
        if next.insert(a, b).is_some() {
            return Err(format!(
                "the merged outline would touch itself at vertex {a}"
            ));
        }
    }
    let hole = || "the merged rooms would enclose a hole or fall apart".to_owned();
    let start = boundary.first().ok_or_else(hole)?.0;
    let mut cycle = vec![start];
    let mut cur = next[start];
    while cur != start {
        if cycle.len() > boundary.len() {
            return Err(hole());
        }
        cycle.push(cur);
        cur = *next.get(cur).ok_or_else(hole)?;
    }
    if cycle.len() != boundary.len() {
        return Err(hole());
    }
    if signed_area(first_points.as_deref().unwrap_or_default()) < 0.0 {
        cycle.reverse();
    }

    // Drop vertices on a straight stretch that no other room on this floor uses.
    let others: HashSet<&str> = (0..f.rooms.len())
        .filter(|i| !idx.contains(i))
        .flat_map(|i| f.rooms[i].outline.iter().map(String::as_str))
        .collect();
    let at = |v: &str| f.vertices[v];
    let mut changed = true;
    while changed && cycle.len() > 3 {
        changed = false;
        let n = cycle.len();
        for i in 0..n {
            if others.contains(cycle[i]) {
                continue;
            }
            let (t, d) = project(
                at(cycle[i]),
                at(cycle[(i + n - 1) % n]),
                at(cycle[(i + 1) % n]),
            );
            if d < 2e-3 && t > 0.0 && t < 1.0 {
                cycle.remove(i);
                changed = true;
                break;
            }
        }
    }
    let first = &f.rooms[idx[0]].outline;
    if let Some(pos) = first.iter().find_map(|v| cycle.iter().position(|c| c == v)) {
        cycle.rotate_left(pos);
    }
    let outline: Vec<String> = cycle.into_iter().map(str::to_owned).collect();
    if !is_simple(&points(&outline).expect("vertices exist")) {
        return Err(hole());
    }
    let group: Vec<String> = group.into_iter().map(str::to_owned).collect();

    // The wall each opening sat on, to find those whose wall goes away.
    let before: Vec<Option<String>> = f
        .openings
        .iter()
        .map(|o| {
            nearest_edge(f, o.at, false)
                .filter(|(_, d)| *d <= OPENING_MAX_DISTANCE)
                .map(|(k, _)| k)
        })
        .collect();
    let first = idx[0];
    f.rooms[first].outline = outline;
    if let Some(source) = source {
        f.rooms[first].source = source;
    }
    let gone: HashSet<usize> = idx[1..].iter().copied().collect();
    let rooms: Vec<String> = idx[1..].iter().map(|&i| f.rooms[i].id.clone()).collect();
    let mut i = 0;
    f.rooms.retain(|_| {
        i += 1;
        !gone.contains(&(i - 1))
    });

    let used: HashSet<&String> = f.rooms.iter().flat_map(|r| &r.outline).collect();
    let vertices: Vec<String> = group
        .into_iter()
        .filter(|v| !used.contains(v) && f.vertices.contains_key(v))
        .collect();
    for v in &vertices {
        f.vertices.remove(v);
    }
    let all: HashSet<String> = edge_list(f, true).into_iter().map(|(k, ..)| k).collect();
    if let Some(edges) = &mut f.edges {
        edges.retain(|k, _| all.contains(k));
    }
    let live: HashSet<String> = edge_list(f, false).into_iter().map(|(k, ..)| k).collect();
    let mut openings = Vec::new();
    let keep: Vec<bool> = f
        .openings
        .iter()
        .zip(&before)
        .map(|(o, wall)| {
            let kept = wall.as_ref().is_none_or(|k| live.contains(k))
                || nearest_edge(f, o.at, false).is_some_and(|(_, d)| d < 0.01);
            if !kept {
                openings.push(o.id.clone());
            }
            kept
        })
        .collect();
    let mut keep = keep.into_iter();
    f.openings.retain(|_| keep.next().unwrap_or(true));
    Ok(Merged {
        rooms,
        openings,
        vertices,
    })
}

/// The outline with the candidate vertices that lie on its edges put in (T-junctions).
fn with_inserted(f: &Floor, outline: &[String], candidates: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for i in 0..outline.len() {
        let (a, b) = (&outline[i], &outline[(i + 1) % outline.len()]);
        let (pa, pb) = (f.vertices[a], f.vertices[b]);
        out.push(a.clone());
        let mut mids: Vec<(f64, &str)> = Vec::new();
        for &v in candidates {
            if outline.iter().chain(&out).any(|x| x == v) {
                continue;
            }
            let Some(&p) = f.vertices.get(v) else {
                continue;
            };
            let (t, d) = project(p, pa, pb);
            if d < 1e-3 && t > 1e-6 && t < 1.0 - 1e-6 {
                mids.push((t, v));
            }
        }
        mids.sort_by(|x, y| x.0.total_cmp(&y.0));
        out.extend(mids.into_iter().map(|(_, v)| v.to_owned()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tests::small, validate, Severity, SCHEMA};

    const AT: &str = "2026-12-10T12:00:00Z";

    /// A floor from vertices and `(stack, outline)` rooms.
    fn floor(id: &str, vertices: &[(&str, [f64; 2])], rooms: &[(&str, &[&str])]) -> Floor {
        serde_json::from_value(json!({
            "id": id,
            "level": id.parse::<i64>().unwrap(),
            "vertices": vertices.iter().map(|(v, p)| (v.to_string(), json!(p))).collect::<serde_json::Map<_, _>>(),
            "rooms": rooms.iter().map(|(s, o)| json!({ "id": format!("{id}-{s}"), "stack": s, "outline": o })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn opts(stacks: &[&str]) -> MergeOptions {
        MergeOptions {
            stacks: stacks.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn no_errors(m: &Model) {
        let errors: Vec<_> = validate(m)
            .into_iter()
            .filter(|i| i.severity == Severity::Error)
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn two_rooms_and_the_door_between_them() {
        let mut m = small();
        let mut door = m.floors[0].openings[0].clone();
        (door.id, door.kind, door.at) = ("0-o02".into(), crate::OpeningType::Door, [4.0, 1.5]);
        m.floors[0].openings.push(door);
        let report = merge(
            &mut m,
            &MergeOptions {
                source: Some(Source::User),
                ..opts(&["a01", "a02"])
            },
            AT,
        )
        .unwrap();
        let f = &m.floors[0];
        assert_eq!(f.rooms.len(), 1);
        let r = &f.rooms[0];
        assert_eq!(
            (r.id.as_str(), r.name.as_str(), r.source),
            ("0-a01", "Shop", Source::User)
        );
        assert_eq!(r.outline, ["v1", "v3", "v6", "v4"]);
        // The window stays on the now longer wall; the override of v1|v2 goes with the edge.
        let openings: Vec<&str> = f.openings.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(openings, ["0-o01"]);
        assert!(f.edges.as_ref().unwrap().is_empty());
        assert_eq!(m.retired, ["0-a02", "0-o02", "v2", "v5"]);
        assert_eq!(report.removed_openings, ["0-o02"]);
        assert_eq!(
            (m.history[0].op.as_str(), m.history[0].floors.as_slice()),
            ("merge", &["0".to_owned()][..])
        );
        no_errors(&m);
    }

    const GRID: [(&str, [f64; 2]); 9] = [
        ("a", [0.0, 0.0]),
        ("b", [4.0, 0.0]),
        ("c", [8.0, 0.0]),
        ("d", [0.0, 3.0]),
        ("e", [4.0, 3.0]),
        ("g", [8.0, 3.0]),
        ("h", [0.0, 6.0]),
        ("i", [4.0, 6.0]),
        ("j", [8.0, 6.0]),
    ];

    #[test]
    fn three_rooms_into_an_l_and_a_floor_where_they_do_not_touch() {
        let ground = floor(
            "0",
            &GRID,
            &[
                ("s1", &["a", "b", "e", "d"]),
                ("s2", &["b", "c", "g", "e"]),
                ("s3", &["d", "e", "i", "h"]),
                ("s4", &["e", "g", "j", "i"]),
            ],
        );
        // Upstairs s2 stands apart from s1.
        let upper = floor(
            "1",
            &[
                ("a", [0.0, 0.0]),
                ("b", [4.0, 0.0]),
                ("d", [0.0, 3.0]),
                ("e", [4.0, 3.0]),
                ("x", [5.0, 0.0]),
                ("y", [5.0, 3.0]),
                ("c", [8.0, 0.0]),
                ("g", [8.0, 3.0]),
            ],
            &[("s1", &["a", "b", "e", "d"]), ("s2", &["x", "c", "g", "y"])],
        );
        let mut m = Model {
            schema: SCHEMA.into(),
            floors: vec![ground, upper],
            ..Default::default()
        };
        let report = merge(&mut m, &opts(&["s1", "s2", "s3"]), AT).unwrap();
        assert_eq!(report.done, ["0"]);
        assert_eq!(
            report.skipped,
            [("1".to_owned(), "no room with stack s3".to_owned())]
        );
        let f = &m.floors[0];
        assert_eq!(f.rooms[0].outline, ["a", "c", "g", "e", "i", "h"]);
        assert_eq!(f.rooms.len(), 2);
        assert!(!f.vertices.contains_key("b") && !f.vertices.contains_key("d"));
        // b and d are still used upstairs, so they are not retired.
        assert_eq!(m.retired, ["0-s2", "0-s3"]);
        no_errors(&m);

        let report = merge(
            &mut m,
            &MergeOptions {
                floors: Some(vec!["1".into()]),
                ..opts(&["s1", "s2"])
            },
            AT,
        )
        .unwrap();
        assert!(report.done.is_empty());
        assert_eq!(
            report.skipped,
            [(
                "1".to_owned(),
                "room 1-s2 shares no wall with the others".to_owned()
            )]
        );
        assert_eq!(m.history.len(), 1);
    }
}
