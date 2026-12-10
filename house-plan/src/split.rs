//! Splitting a room in two along a straight cut between two points of its outline, floor by
//! floor, as the editor's split does (`opSplit` in plan-core.js).

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use crate::{
    geometry::{
        distance, is_simple, point_in_polygon, project, segments_touch, signed_area,
        strictly_inside,
    },
    name_of, next_vertex_id,
    validate::{edge_key, is_id},
    Confidence, EdgeOverride, EdgeType, Floor, HistoryEntry, Model, Point, Room, Source,
};

/// Which piece keeps the room's ID. Left and right as seen going from `from` to `to` on the
/// drawing (y grows downwards).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keep {
    Left,
    Right,
    #[default]
    Largest,
}

#[derive(Clone, Debug, Default)]
pub struct SplitOptions {
    pub stack: String,
    /// `None`: every floor that has the stack.
    pub floors: Option<Vec<String>>,
    pub from: Point,
    pub to: Point,
    /// The other piece becomes `<floor>-<new_stack>`.
    pub new_stack: String,
    pub keep: Keep,
    /// Written as an override on the new wall, if either is given.
    pub edge_type: Option<EdgeType>,
    pub confidence: Option<Confidence>,
    /// Set on both pieces.
    pub source: Option<Source>,
    /// The history entry's note.
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SplitReport {
    pub floors: Vec<String>,
    /// The new rooms' IDs.
    pub rooms: Vec<String>,
    /// Vertex IDs handed out for the first time.
    pub created: Vec<String>,
}

/// A point this close to a vertex or an edge of the outline is taken to be on it (m).
const SNAP: f64 = 0.01;
/// Vertices this close are the same spot (m).
const SAME: f64 = 1e-3;

/// Splits on every given floor or on none: any floor that does not work is an error.
pub fn split(model: &mut Model, opts: &SplitOptions, at: &str) -> Result<SplitReport> {
    ensure!(
        is_id(&opts.new_stack),
        "malformed stack {:?}",
        opts.new_stack
    );
    let has = |f: &Floor| f.rooms.iter().any(|r| r.stack == opts.stack);
    let floors: Vec<String> = match &opts.floors {
        Some(ids) => {
            for id in ids {
                let f = model.floors.iter().find(|f| &f.id == id);
                let f = f.with_context(|| format!("no floor {id}"))?;
                ensure!(has(f), "floor {id} has no room with stack {}", opts.stack);
            }
            ids.clone()
        }
        None => model
            .floors
            .iter()
            .filter(|f| has(f))
            .map(|f| f.id.clone())
            .collect(),
    };
    ensure!(
        !floors.is_empty(),
        "no floor has a room with stack {}",
        opts.stack
    );
    let mut work = model.clone();
    let mut report = SplitReport::default();
    for id in &floors {
        let new_id = format!("{id}-{}", opts.new_stack);
        ensure!(
            !work.retired.contains(&new_id),
            "{new_id} is retired and is not handed out again"
        );
        let fi = work
            .floors
            .iter()
            .position(|f| &f.id == id)
            .expect("checked");
        let p = point_on_outline(&mut work, fi, &opts.stack, opts.from, &mut report.created)
            .with_context(|| format!("floor {id}"))?;
        let q = point_on_outline(&mut work, fi, &opts.stack, opts.to, &mut report.created)
            .with_context(|| format!("floor {id}"))?;
        split_floor(&mut work.floors[fi], opts, &p, &q, &new_id)
            .with_context(|| format!("floor {id}"))?;
        report.rooms.push(new_id);
    }
    report.floors = floors;
    *model = work;
    let mut args = json!({
        "stack": opts.stack,
        "from": opts.from,
        "to": opts.to,
        "newStack": opts.new_stack,
        "keep": format!("{:?}", opts.keep).to_lowercase(),
        "created": report.created,
    });
    if let Some(v) = opts.edge_type {
        args["edgeType"] = Value::String(name_of(&v));
    }
    if let Some(v) = opts.confidence {
        args["confidence"] = Value::String(name_of(&v));
    }
    if let Some(v) = opts.source {
        args["source"] = Value::String(name_of(&v));
    }
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "split".into(),
        floors: report.floors.clone(),
        args,
        note: opts.note.clone(),
        extra: Default::default(),
    });
    Ok(report)
}

/// The outline vertex at `at`, put in on its edge (in every room that has the edge) if there is
/// none yet. Its ID is the one this spot has on another floor, or a new one.
fn point_on_outline(
    model: &mut Model,
    fi: usize,
    stack: &str,
    at: Point,
    created: &mut Vec<String>,
) -> Result<String> {
    let f = &model.floors[fi];
    let room = f.rooms.iter().find(|r| r.stack == stack).expect("checked");
    let o = &room.outline;
    let spot = |v: &String| f.vertices.get(v).copied().unwrap_or([f64::NAN; 2]);
    if let Some(v) = o.iter().find(|v| distance(spot(v), at) < SNAP) {
        return Ok(v.clone());
    }
    let n = o.len();
    let mut best: Option<(usize, f64, f64)> = None;
    for i in 0..n {
        let (t, d) = project(at, spot(&o[i]), spot(&o[(i + 1) % n]));
        if d < SNAP && t > 0.0 && t < 1.0 && best.is_none_or(|b| d < b.2) {
            best = Some((i, t, d));
        }
    }
    let Some((i, t, _)) = best else {
        bail!(
            "({}, {}) is not on the outline of room {}",
            at[0],
            at[1],
            room.id
        );
    };
    let (a, b) = (o[i].clone(), o[(i + 1) % n].clone());
    let (pa, pb) = (spot(&a), spot(&b));
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let pt = [
        r3(pa[0] + (pb[0] - pa[0]) * t),
        r3(pa[1] + (pb[1] - pa[1]) * t),
    ];
    let here = f.vertices.iter().find(|(_, p)| distance(**p, pt) < SAME);
    let elsewhere = || {
        model.floors.iter().find_map(|g| {
            g.vertices
                .iter()
                .find(|(v, p)| distance(**p, pt) < SAME && !f.vertices.contains_key(*v))
        })
    };
    let (id, pt) = match here.or_else(elsewhere) {
        Some((v, p)) => (v.clone(), *p),
        None => {
            let id = next_vertex_id(model);
            created.push(id.clone());
            (id, pt)
        }
    };
    let f = &mut model.floors[fi];
    f.vertices.insert(id.clone(), pt);
    insert_on_edge(f, &a, &b, &id);
    Ok(id)
}

/// Puts vertex `id` between `a` and `b` in every outline with the edge a–b; an override on
/// that edge goes to both halves.
fn insert_on_edge(f: &mut Floor, a: &str, b: &str, id: &str) {
    for r in &mut f.rooms {
        let n = r.outline.len();
        if let Some(i) = (0..n).find(|&i| {
            let (u, w) = (&r.outline[i], &r.outline[(i + 1) % n]);
            (u == a && w == b) || (u == b && w == a)
        }) {
            r.outline.insert(i + 1, id.to_owned());
        }
    }
    if let Some(edges) = &mut f.edges {
        if let Some(e) = edges.remove(&edge_key(a, b)) {
            edges.insert(edge_key(a, id), e.clone());
            edges.insert(edge_key(id, b), e);
        }
    }
}

fn split_floor(f: &mut Floor, opts: &SplitOptions, p: &str, q: &str, new_id: &str) -> Result<()> {
    ensure!(
        !f.rooms.iter().any(|r| r.stack == opts.new_stack),
        "there is a room with stack {} already",
        opts.new_stack
    );
    let ri = f
        .rooms
        .iter()
        .position(|r| r.stack == opts.stack)
        .expect("checked");
    let room = &f.rooms[ri];
    let points = |o: &[String]| -> Vec<Point> { o.iter().map(|v| f.vertices[v]).collect() };
    let o = room.outline.clone();
    ensure!(
        o.iter().all(|v| f.vertices.contains_key(v)) && is_simple(&points(&o)),
        "room {} has an invalid outline",
        room.id
    );
    let n = o.len();
    let i = o.iter().position(|v| v == p).expect("on the outline");
    let j = o.iter().position(|v| v == q).expect("on the outline");
    ensure!(i != j, "both points are the same vertex {p}");
    ensure!(
        (i + 1) % n != j && (j + 1) % n != i,
        "the cut runs along the wall {p}–{q} of room {}, not through it",
        room.id
    );
    let (pp, pq) = (f.vertices[p], f.vertices[q]);
    let crosses = (0..n).any(|k| {
        let (u, w) = (&o[k], &o[(k + 1) % n]);
        ![u, w].iter().any(|v| *v == p || *v == q)
            && segments_touch(pp, pq, f.vertices[u], f.vertices[w])
    });
    let mid = [(pp[0] + pq[0]) / 2.0, (pp[1] + pq[1]) / 2.0];
    ensure!(
        !crosses && strictly_inside(mid, &points(&o)),
        "the cut {p}–{q} does not run inside room {}",
        room.id
    );
    let slice = |s: usize, e: usize| -> Vec<String> {
        let mut out = vec![o[s].clone()];
        let mut k = s;
        while k != e {
            k = (k + 1) % n;
            out.push(o[k].clone());
        }
        out
    };
    let (a, b) = (slice(i, j), slice(j, i));
    let (area_a, area_b) = (
        signed_area(&points(&a)).abs(),
        signed_area(&points(&b)).abs(),
    );
    ensure!(
        area_a >= 1e-4 && area_b >= 1e-4,
        "a piece of room {} would have no area",
        room.id
    );
    // Left of p→q on the drawing: y grows downwards, so the normal (dy, -dx).
    let len = distance(pp, pq);
    let probe = [
        mid[0] + (pq[1] - pp[1]) / len * 1e-3,
        mid[1] - (pq[0] - pp[0]) / len * 1e-3,
    ];
    let left_is_a = point_in_polygon(probe, &points(&a));
    let keep_a = match opts.keep {
        Keep::Left => left_is_a,
        Keep::Right => !left_is_a,
        Keep::Largest => area_a > area_b || (area_a == area_b && !left_is_a),
    };
    let (keep, new) = if keep_a { (a, b) } else { (b, a) };
    let first = o
        .iter()
        .find(|v| keep.contains(v) && !new.contains(v))
        .unwrap_or(&keep[0]);
    let at = keep.iter().position(|v| v == first).unwrap_or(0);
    let mut kept = keep.clone();
    kept.rotate_left(at);

    let room = &mut f.rooms[ri];
    room.outline = kept;
    if let Some(source) = opts.source {
        room.source = source;
    }
    let piece = Room {
        id: new_id.to_owned(),
        stack: opts.new_stack.clone(),
        name: String::new(),
        number: None,
        outline: new,
        note: String::new(),
        extra: Default::default(),
        ..room.clone()
    };
    f.rooms.insert(ri + 1, piece);
    if opts.edge_type.is_some() || opts.confidence.is_some() {
        f.edges.get_or_insert_default().insert(
            edge_key(p, q),
            EdgeOverride {
                kind: opts.edge_type,
                confidence: opts.confidence,
                extra: Default::default(),
            },
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{merge, tests::small, validate, MergeOptions, Severity};

    const AT: &str = "2026-12-10T12:00:00Z";

    fn opts(stack: &str, from: Point, to: Point, new_stack: &str) -> SplitOptions {
        SplitOptions {
            stack: stack.into(),
            from,
            to,
            new_stack: new_stack.into(),
            ..Default::default()
        }
    }

    fn no_issues(m: &Model) {
        let issues = validate(m);
        assert!(
            issues.iter().all(|i| i.severity != Severity::Error),
            "{issues:#?}"
        );
    }

    /// Cutting the shop across its middle: one new point on the shared wall goes into the
    /// neighbour too, and the window stays where it is.
    #[test]
    fn a_cut_from_the_outer_wall_to_the_shared_wall() {
        let mut m = small();
        let report = split(
            &mut m,
            &SplitOptions {
                keep: Keep::Left,
                edge_type: Some(EdgeType::Partition),
                confidence: Some(Confidence::Unknown),
                ..opts("a01", [0.0, 1.5], [4.004, 1.5], "a03")
            },
            AT,
        )
        .unwrap();
        assert_eq!(report.created, ["v007", "v008"]);
        let f = &m.floors[0];
        assert_eq!(
            (f.vertices["v007"], f.vertices["v008"]),
            ([0.0, 1.5], [4.0, 1.5])
        );
        // Going east, left is north (y smaller): the shop keeps the piece along v1|v2.
        let outlines: Vec<(&str, Vec<&str>)> = f
            .rooms
            .iter()
            .map(|r| {
                (
                    r.id.as_str(),
                    r.outline.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            outlines,
            [
                ("0-a01", vec!["v1", "v2", "v008", "v007"]),
                ("0-a03", vec!["v008", "v5", "v4", "v007"]),
                ("0-a02", vec!["v2", "v3", "v6", "v5", "v008"]),
            ]
        );
        assert_eq!(
            (f.rooms[1].name.as_str(), f.rooms[1].kind),
            ("", crate::Kind::Shop)
        );
        assert_eq!(f.openings.len(), 1);
        let e = &f.edges.as_ref().unwrap()["v007|v008"];
        assert_eq!(
            (e.kind, e.confidence),
            (Some(EdgeType::Partition), Some(Confidence::Unknown))
        );
        assert_eq!(m.history[0].op, "split");
        no_issues(&m);
    }

    /// Two floors: the new point gets one ID on both; a stack missing on a named floor, a point
    /// off the outline and a cut along a wall are errors that leave the model as it was.
    #[test]
    fn shared_ids_across_floors_and_refusals() {
        let mut m = small();
        let mut upper = m.floors[0].clone();
        (upper.id, upper.level) = ("1".into(), 1);
        upper.openings.clear();
        for r in &mut upper.rooms {
            r.id = format!("1-{}", r.stack);
        }
        m.floors.push(upper);
        let before = m.clone();

        let refused = [
            (opts("a01", [0.0, 1.5], [4.0, 1.5], "a01"), "already"),
            (
                opts("a01", [0.5, 1.5], [4.0, 1.5], "a03"),
                "not on the outline",
            ),
            (opts("a01", [0.0, 0.0], [4.0, 0.0], "a03"), "along the wall"),
            (opts("a01", [0.0, 0.0], [0.0, 3.0], "a03"), "along the wall"),
        ];
        for (o, why) in refused {
            let e = format!("{:#}", split(&mut m, &o, AT).unwrap_err());
            assert!(e.contains(why), "{e}");
        }
        m.floors[1].rooms.retain(|r| r.stack != "a02");
        let e = split(
            &mut m,
            &SplitOptions {
                floors: Some(vec!["0".into(), "1".into()]),
                ..opts("a02", [6.0, 0.0], [6.0, 3.0], "a03")
            },
            AT,
        )
        .unwrap_err();
        assert!(e.to_string().contains("floor 1 has no room with stack a02"));
        m.floors[1].rooms = before.floors[1].rooms.clone();
        assert_eq!(m, before);

        let cut = opts("a02", [5.0, 0.0], [5.0, 3.0], "a03");
        let report = split(&mut m, &cut, AT).unwrap();
        assert_eq!(report.floors, ["0", "1"]);
        assert_eq!(report.created, ["v007", "v008"]);
        for f in &m.floors {
            assert_eq!(f.vertices["v007"], [5.0, 0.0]);
            // The larger piece keeps the ID.
            let r = f.rooms.iter().find(|r| r.stack == "a02").unwrap();
            assert_eq!(r.outline, ["v3", "v6", "v008", "v007"]);
        }
        no_issues(&m);

        // Merged back, the pieces leave the cut's points behind as retired IDs.
        merge(
            &mut m,
            &MergeOptions {
                stacks: vec!["a02".into(), "a03".into()],
                ..Default::default()
            },
            AT,
        )
        .unwrap();
        for id in ["0-a03", "1-a03", "v007", "v008"] {
            assert!(m.retired.contains(&id.to_owned()), "{id}");
        }
        let e = split(&mut m, &cut, AT).unwrap_err();
        assert!(e.to_string().contains("retired"));
    }
}
