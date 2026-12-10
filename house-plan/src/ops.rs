//! The command line's edits: a first `current` draft from a traced `historic` model, copying
//! a floor, setting floor fields and marking rooms by stack (merging: `merge.rs`). All text that ends up in the model comes from the options.

use std::collections::{BTreeSet, HashSet};

use anyhow::{bail, ensure, Result};
use serde_json::{json, Map, Value};

use crate::{
    name_of,
    validate::{edge_keys, nearest_edge, OPENING_MAX_DISTANCE},
    Confidence, EdgeType, Floor, FloorStatus, HistoryEntry, Kind, Model, Opening, OpeningType,
    Point, Room, Source, State, Variant,
};

#[derive(Clone, Debug, Default)]
pub struct DraftOptions {
    /// The floors to create above the ground floor; each one's ID is its level.
    pub levels: Vec<i64>,
    /// Their names, in the order of `levels` (default: the floor ID).
    pub names: Vec<String>,
    /// Replaces the ground floor's name.
    pub ground_name: Option<String>,
    pub ground_note: Option<String>,
    pub upper_note: Option<String>,
    /// Stacks that stand on the ground only (sheds, outbuildings) and are not copied up.
    pub ground_only: Vec<String>,
    /// Replaces `building.note`.
    pub note: Option<String>,
    /// Put before every underlay image path (with a `/` between if it has none).
    pub underlay_prefix: Option<String>,
    /// Kept as the note of a copied room with a name; `{name}` is the historic name.
    pub carried_name_note: Option<String>,
    /// Wraps a copied room's own note; `{note}` is that note.
    pub source_note: Option<String>,
    /// Recorded in the history entry (the source file's name).
    pub source: String,
}

/// A `current` model from a `historic` one: its ground floor (level 0), every room unknown and
/// historic, and an inferred copy of it for each level. Other source floors are left out.
pub fn draft(source: &Model, opts: &DraftOptions, at: &str) -> Result<Model> {
    let mut grounds = source.floors.iter().filter(|f| f.level == 0);
    let (Some(ground), None) = (grounds.next(), grounds.next()) else {
        bail!("the source needs exactly one floor with level 0");
    };
    ensure!(!opts.levels.is_empty(), "no levels to draft");
    ensure!(
        opts.names.is_empty() || opts.names.len() == opts.levels.len(),
        "{} names for {} levels",
        opts.names.len(),
        opts.levels.len()
    );
    let mut ids = HashSet::from([ground.id.clone()]);
    for level in &opts.levels {
        ensure!(
            *level > 0,
            "level {level}: only levels above the ground floor (> 0) can be drafted"
        );
        ensure!(
            ids.insert(level.to_string()),
            "floor ID {level} would be used twice"
        );
    }

    let mut ground = ground.clone();
    for r in &mut ground.rooms {
        r.confidence = Confidence::Unknown;
        r.source = Source::Historic;
    }
    if let Some(name) = &opts.ground_name {
        ground.name = name.clone();
    }
    if let Some(note) = &opts.ground_note {
        ground.note = note.clone();
    }
    if let Some(prefix) = opts.underlay_prefix.as_deref().filter(|p| !p.is_empty()) {
        let sep = if prefix.ends_with('/') { "" } else { "/" };
        for u in &mut ground.underlays {
            u.image = format!("{prefix}{sep}{}", u.image);
        }
    }
    let keep = |r: &Room| !opts.ground_only.contains(&r.stack);
    let rules = CopyRules {
        note: opts.upper_note.as_deref().unwrap_or_default(),
        carried_name_note: opts.carried_name_note.as_deref(),
        source_note: opts.source_note.as_deref(),
        keep: &keep,
        taken: &[],
    };
    let mut floors = vec![ground.clone()];
    for (i, level) in opts.levels.iter().enumerate() {
        let id = level.to_string();
        let name = opts.names.get(i).cloned().unwrap_or_else(|| id.clone());
        floors.push(copy_floor(&ground, &id, name, *level, &rules));
    }

    let mut building = source.building.clone();
    building.variant = Variant::Current;
    if let Some(note) = &opts.note {
        building.note = note.clone();
    }
    let floor_ids = floors.iter().map(|f| f.id.clone()).collect();
    Ok(Model {
        schema: source.schema.clone(),
        building,
        sections: source.sections.clone(),
        floors,
        retired: Vec::new(),
        history: vec![HistoryEntry {
            at: at.to_owned(),
            op: "draft".into(),
            floors: floor_ids,
            args: json!({ "source": opts.source, "ground": ground.id, "levels": opts.levels }),
            note: String::new(),
            extra: Default::default(),
        }],
        extra: source.extra.clone(),
    })
}

/// How a floor is copied (draft's upper floors, add-floor).
struct CopyRules<'a> {
    note: &'a str,
    carried_name_note: Option<&'a str>,
    source_note: Option<&'a str>,
    /// Besides outdoor and removed rooms, which are never copied.
    keep: &'a dyn Fn(&Room) -> bool,
    /// Opening IDs not to hand out (retired ones).
    taken: &'a [String],
}

/// Same vertex IDs and stacks; rooms inferred, unknown and unnamed (stairs stay stairs); only
/// windows that still sit on a wall; unused vertices and edge overrides dropped.
fn copy_floor(src: &Floor, id: &str, name: String, level: i64, rules: &CopyRules) -> Floor {
    let rooms: Vec<Room> = src
        .rooms
        .iter()
        .filter(|r| r.kind != Kind::Outdoor && r.state != State::Removed && (rules.keep)(r))
        .map(|r| {
            let mut note = Vec::new();
            if let (Some(template), false) = (rules.carried_name_note, r.name.is_empty()) {
                note.push(template.replace("{name}", &r.name));
            }
            if !r.note.is_empty() {
                note.push(match rules.source_note {
                    Some(template) => template.replace("{note}", &r.note),
                    None => r.note.clone(),
                });
            }
            Room {
                id: format!("{id}-{}", r.stack),
                name: String::new(),
                number: None,
                kind: if r.kind == Kind::Stairs {
                    Kind::Stairs
                } else {
                    Kind::Unknown
                },
                confidence: Confidence::Unknown,
                source: Source::Inferred,
                note: note.join(" "),
                ..r.clone()
            }
        })
        .collect();
    let used: HashSet<&String> = rooms.iter().flat_map(|r| &r.outline).collect();
    let mut floor = Floor {
        id: id.to_owned(),
        name,
        level,
        status: FloorStatus::Draft,
        note: rules.note.to_owned(),
        underlays: Vec::new(),
        vertices: src
            .vertices
            .iter()
            .filter(|(v, _)| used.contains(v))
            .map(|(v, p)| (v.clone(), *p))
            .collect(),
        rooms,
        edges: None,
        openings: Vec::new(),
        extra: Default::default(),
    };
    let mut number = 0;
    for o in src
        .openings
        .iter()
        .filter(|o| o.kind == OpeningType::Window)
    {
        if nearest_edge(&floor, o.at, false).is_none_or(|(_, d)| d > OPENING_MAX_DISTANCE) {
            continue;
        }
        let new_id = loop {
            number += 1;
            let candidate = format!("{id}-o{number:02}");
            if !rules.taken.contains(&candidate) {
                break candidate;
            }
        };
        floor.openings.push(Opening {
            id: new_id,
            confidence: Confidence::Unknown,
            ..o.clone()
        });
    }
    let live = edge_keys(&floor, true);
    floor.edges = src.edges.as_ref().map(|edges| {
        edges
            .iter()
            .filter(|(k, _)| live.contains_key(*k))
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect()
    });
    floor
}

#[derive(Clone, Debug, Default)]
pub struct AddFloorOptions {
    pub id: String,
    pub level: i64,
    pub name: String,
    /// The floor to copy.
    pub from: String,
    pub note: Option<String>,
    /// Copy only these stacks (`None`: all).
    pub only_stacks: Option<Vec<String>>,
    pub without_stacks: Vec<String>,
    pub carried_name_note: Option<String>,
    pub source_note: Option<String>,
}

/// A new floor copied from another by the rules of `draft`'s upper floors, appended.
pub fn add_floor(model: &mut Model, opts: &AddFloorOptions, at: &str) -> Result<()> {
    ensure!(
        !opts.id.is_empty()
            && opts
                .id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
        "floor ID {:?}: lower-case letters and digits only",
        opts.id
    );
    ensure!(
        model.floors.iter().all(|f| f.id != opts.id),
        "floor {} exists already",
        opts.id
    );
    let src = model
        .floors
        .iter()
        .find(|f| f.id == opts.from)
        .ok_or_else(|| anyhow::anyhow!("no floor {}", opts.from))?;
    for stack in opts
        .only_stacks
        .iter()
        .flatten()
        .chain(&opts.without_stacks)
    {
        ensure!(
            src.rooms.iter().any(|r| &r.stack == stack),
            "no room with stack {stack} on floor {}",
            src.id
        );
    }
    let keep = |r: &Room| {
        !opts.without_stacks.contains(&r.stack)
            && opts
                .only_stacks
                .as_ref()
                .is_none_or(|only| only.contains(&r.stack))
    };
    let rules = CopyRules {
        note: opts.note.as_deref().unwrap_or_default(),
        carried_name_note: opts.carried_name_note.as_deref(),
        source_note: opts.source_note.as_deref(),
        keep: &keep,
        taken: &model.retired,
    };
    let floor = copy_floor(src, &opts.id, opts.name.clone(), opts.level, &rules);
    if let Some(r) = floor.rooms.iter().find(|r| model.retired.contains(&r.id)) {
        bail!("room ID {} is retired and cannot be used again", r.id);
    }
    model.floors.push(floor);
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "add-floor".into(),
        floors: vec![opts.id.clone()],
        args: json!({ "from": opts.from, "id": opts.id, "name": opts.name, "level": opts.level }),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct FloorOptions {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<FloorStatus>,
    pub note: Option<String>,
}

/// Sets a floor's name, status or note.
pub fn set_floor(model: &mut Model, opts: &FloorOptions, at: &str) -> Result<()> {
    let f = model
        .floors
        .iter_mut()
        .find(|f| f.id == opts.id)
        .ok_or_else(|| anyhow::anyhow!("no floor {}", opts.id))?;
    let mut args = Map::new();
    if let Some(v) = &opts.name {
        f.name = v.clone();
        args.insert("name".into(), v.clone().into());
    }
    if let Some(v) = opts.status {
        f.status = v;
        args.insert("status".into(), name_of(&v).into());
    }
    if let Some(v) = &opts.note {
        f.note = v.clone();
        args.insert("note".into(), v.clone().into());
    }
    ensure!(!args.is_empty(), "nothing to set (name, status or note)");
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "floor".into(),
        floors: vec![opts.id.clone()],
        args: Value::Object(args),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct MarkOptions {
    pub stacks: Vec<String>,
    /// `None`: every floor.
    pub floors: Option<Vec<String>>,
    pub state: Option<State>,
    pub confidence: Option<Confidence>,
    pub kind: Option<Kind>,
    pub source: Option<Source>,
    /// `{floor}` in `name` and `note` stands for the floor's ID.
    pub name: Option<String>,
    /// The room number; `{floor}` stands for the floor's ID, empty clears it.
    pub number: Option<String>,
    pub note: Option<String>,
    /// Add `note` after the existing one (separated by a space) instead of replacing it.
    pub append_note: bool,
}

/// Sets the given fields on every room with those stacks on those floors and records one
/// history entry. Returns how many rooms it touched.
pub fn mark(model: &mut Model, opts: &MarkOptions, at: &str) -> Result<usize> {
    ensure!(!opts.stacks.is_empty(), "no stacks given");
    let mut args = Map::new();
    args.insert("stacks".into(), json!(opts.stacks));
    if let Some(v) = opts.state {
        args.insert("state".into(), name_of(&v).into());
    }
    if let Some(v) = opts.confidence {
        args.insert("confidence".into(), name_of(&v).into());
    }
    if let Some(v) = opts.kind {
        args.insert("kind".into(), name_of(&v).into());
    }
    if let Some(v) = opts.source {
        args.insert("source".into(), name_of(&v).into());
    }
    if let Some(v) = &opts.name {
        args.insert("name".into(), v.clone().into());
    }
    if let Some(v) = &opts.number {
        args.insert("number".into(), v.clone().into());
    }
    if let Some(v) = &opts.note {
        args.insert("note".into(), v.clone().into());
        if opts.append_note {
            args.insert("append_note".into(), true.into());
        }
    }
    ensure!(
        args.len() > 1,
        "nothing to set (state, confidence, kind, source, name, number or note)"
    );
    if let Some(floors) = &opts.floors {
        for id in floors {
            ensure!(model.floors.iter().any(|f| &f.id == id), "no floor {id}");
        }
    }

    let (mut count, mut touched, mut found) = (0, Vec::new(), BTreeSet::new());
    for f in &mut model.floors {
        if opts.floors.as_ref().is_some_and(|ids| !ids.contains(&f.id)) {
            continue;
        }
        let before = count;
        for r in f
            .rooms
            .iter_mut()
            .filter(|r| opts.stacks.contains(&r.stack))
        {
            found.insert(r.stack.clone());
            count += 1;
            if let Some(v) = opts.state {
                r.state = v;
            }
            if let Some(v) = opts.confidence {
                r.confidence = v;
            }
            if let Some(v) = opts.kind {
                r.kind = v;
            }
            if let Some(v) = opts.source {
                r.source = v;
            }
            if let Some(v) = &opts.name {
                r.name = v.replace("{floor}", &f.id);
            }
            if let Some(v) = &opts.number {
                let v = v.replace("{floor}", &f.id);
                r.number = (!v.trim().is_empty()).then(|| v.trim().to_owned());
            }
            match opts.note.as_ref().map(|v| v.replace("{floor}", &f.id)) {
                Some(v) if opts.append_note && !r.note.is_empty() => {
                    r.note = format!("{} {v}", r.note)
                }
                Some(v) => r.note = v,
                None => {}
            }
        }
        if count > before {
            touched.push(f.id.clone());
        }
    }
    let missing: Vec<&str> = opts
        .stacks
        .iter()
        .filter(|s| !found.contains(*s))
        .map(String::as_str)
        .collect();
    ensure!(
        missing.is_empty(),
        "no room with stack {} on these floors",
        missing.join(", ")
    );
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "mark".into(),
        floors: touched,
        args: Value::Object(args),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(count)
}

#[derive(Clone, Debug)]
pub struct PromoteOptions {
    /// `None`: every floor.
    pub floors: Option<Vec<String>>,
    pub from: Confidence,
    pub to: Confidence,
    /// Replaces the note of every opening it changes; `{floor}` stands for the floor's ID.
    pub opening_note: Option<String>,
}

/// Moves every room, wall and opening of those floors from one confidence to another, after
/// somebody has looked at the floor as a whole. Returns how many elements it changed.
pub fn promote(model: &mut Model, opts: &PromoteOptions, at: &str) -> Result<usize> {
    ensure!(opts.from != opts.to, "--from and --to are the same");
    if let Some(floors) = &opts.floors {
        for id in floors {
            ensure!(model.floors.iter().any(|f| &f.id == id), "no floor {id}");
        }
    }
    let (mut count, mut touched) = (0, Vec::new());
    for f in &mut model.floors {
        if opts.floors.as_ref().is_some_and(|ids| !ids.contains(&f.id)) {
            continue;
        }
        let before = count;
        for r in f.rooms.iter_mut().filter(|r| r.confidence == opts.from) {
            r.confidence = opts.to;
            count += 1;
        }
        for e in f.edges.iter_mut().flat_map(|edges| edges.values_mut()) {
            if e.confidence == Some(opts.from) {
                e.confidence = Some(opts.to);
                count += 1;
            }
        }
        for o in f.openings.iter_mut().filter(|o| o.confidence == opts.from) {
            o.confidence = opts.to;
            if let Some(note) = &opts.opening_note {
                o.note = note.replace("{floor}", &f.id);
            }
            count += 1;
        }
        if count > before {
            touched.push(f.id.clone());
        }
    }
    let mut args = Map::new();
    args.insert("from".into(), name_of(&opts.from).into());
    args.insert("to".into(), name_of(&opts.to).into());
    if let Some(v) = &opts.opening_note {
        args.insert("opening_note".into(), v.clone().into());
    }
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "promote".into(),
        floors: touched,
        args: Value::Object(args),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(count)
}

#[derive(Clone, Debug)]
pub struct EdgeOptions {
    pub floor: String,
    /// Any point on the wall, at most [`OPENING_MAX_DISTANCE`] away from it.
    pub at: Point,
    pub kind: Option<EdgeType>,
    pub confidence: Option<Confidence>,
}

/// Sets type or confidence of the wall nearest to a point. Returns the wall's key.
pub fn set_edge(model: &mut Model, opts: &EdgeOptions, at: &str) -> Result<String> {
    ensure!(
        opts.kind.is_some() || opts.confidence.is_some(),
        "nothing to set (type or confidence)"
    );
    let f = model
        .floors
        .iter_mut()
        .find(|f| f.id == opts.floor)
        .ok_or_else(|| anyhow::anyhow!("no floor {}", opts.floor))?;
    let Some((key, d)) = nearest_edge(f, opts.at, false) else {
        bail!("floor {} has no walls", opts.floor);
    };
    ensure!(
        d <= OPENING_MAX_DISTANCE,
        "no wall within {OPENING_MAX_DISTANCE} m of ({}, {}); the nearest is {d:.2} m away",
        opts.at[0],
        opts.at[1]
    );
    let e = f
        .edges
        .get_or_insert_with(Default::default)
        .entry(key.clone())
        .or_default();
    let mut args = Map::new();
    args.insert("edge".into(), key.clone().into());
    if let Some(v) = opts.kind {
        e.kind = Some(v);
        args.insert("type".into(), name_of(&v).into());
    }
    if let Some(v) = opts.confidence {
        e.confidence = Some(v);
        args.insert("confidence".into(), name_of(&v).into());
    }
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "setEdge".into(),
        floors: vec![opts.floor.clone()],
        args: Value::Object(args),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tests::small, validate, Severity};

    const AT: &str = "2026-12-10T12:00:00Z";

    #[test]
    fn draft_copies_the_ground_floor_upwards() {
        let mut source = small();
        // An outdoor yard with its own vertex, and a door that is not carried up.
        let f = &mut source.floors[0];
        f.vertices.insert("v7".into(), [8.0, 6.0]);
        let mut yard = f.rooms[1].clone();
        (yard.id, yard.stack, yard.kind) = ("0-a03".into(), "a03".into(), Kind::Outdoor);
        yard.outline = ["v5", "v6", "v7"].map(String::from).to_vec();
        f.rooms.push(yard.clone());
        (yard.id, yard.stack, yard.kind) = ("0-a04".into(), "a04".into(), Kind::Storage);
        yard.outline = ["v5", "v7", "v8"].map(String::from).to_vec();
        f.vertices.insert("v8".into(), [6.0, 9.0]);
        f.rooms.push(yard);
        let mut door = f.openings[0].clone();
        (door.id, door.kind, door.at) = ("0-o02".into(), OpeningType::Door, [4.0, 1.5]);
        f.openings.push(door);
        f.edges
            .as_mut()
            .unwrap()
            .insert("v5|v7".into(), Default::default());

        let opts = DraftOptions {
            levels: vec![1, 2],
            names: vec!["First".into(), "Second".into()],
            upper_note: Some("guessed".into()),
            ground_name: Some("Ground".into()),
            ground_only: vec!["a04".into()],
            note: Some("drafted".into()),
            underlay_prefix: Some("old".into()),
            carried_name_note: Some("was: {name}.".into()),
            source_note: Some("plan said: {note}".into()),
            source: "historic.json".into(),
            ..Default::default()
        };
        let m = draft(&source, &opts, AT).unwrap();
        assert_eq!(m.building.variant, Variant::Current);
        assert_eq!(m.building.note, "drafted");
        assert!(m.retired.is_empty());
        let ids: Vec<&str> = m.floors.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["0", "1", "2"]);
        let (ground, first) = (&m.floors[0], &m.floors[1]);
        assert_eq!(ground.underlays[0].image, "old/u/scan.png");
        assert!(ground
            .rooms
            .iter()
            .all(|r| r.source == Source::Historic && r.confidence == Confidence::Unknown));
        assert_eq!((ground.name.as_str(), ground.rooms.len()), ("Ground", 4));

        assert_eq!(
            (first.name.as_str(), first.note.as_str()),
            ("First", "guessed")
        );
        let rooms: Vec<(&str, Kind, &str)> = first
            .rooms
            .iter()
            .map(|r| (r.id.as_str(), r.kind, r.note.as_str()))
            .collect();
        assert_eq!(
            rooms,
            [
                ("1-a01", Kind::Unknown, "was: Shop."),
                ("1-a02", Kind::Stairs, "was: Stairs. plan said: steep")
            ]
        );
        assert!(first
            .rooms
            .iter()
            .all(|r| r.name.is_empty() && r.source == Source::Inferred));
        assert!(!first.vertices.contains_key("v7"));
        assert_eq!(
            first.edges.as_ref().unwrap().keys().collect::<Vec<_>>(),
            ["v1|v2"]
        );
        assert_eq!(first.openings.len(), 1);
        assert_eq!(first.openings[0].id, "1-o01");
        assert_eq!(m.floors[2].openings[0].id, "2-o01");
        assert_eq!(m.history.len(), 1);
        assert_eq!(m.history[0].op, "draft");
        let errors = validate(&m)
            .into_iter()
            .filter(|i| i.severity == Severity::Error)
            .count();
        assert_eq!(errors, 0);

        assert!(draft(
            &source,
            &DraftOptions {
                levels: vec![0],
                ..opts.clone()
            },
            AT
        )
        .is_err());
        assert!(draft(
            &source,
            &DraftOptions {
                levels: vec![-1],
                ..opts
            },
            AT
        )
        .is_err());
    }
    #[test]
    fn promote_moves_one_confidence_on_the_named_floors() {
        let mut m = small();
        let f = &mut m.floors[0];
        let id = f.id.clone();
        f.rooms[0].confidence = Confidence::Unknown;
        f.rooms[1].confidence = Confidence::Confirmed;
        for o in &mut f.openings {
            o.confidence = Confidence::Unknown;
        }
        let openings = f.openings.len();
        let opts = PromoteOptions {
            floors: Some(vec![id.clone()]),
            from: Confidence::Unknown,
            to: Confidence::Probable,
            opening_note: Some("seen on {floor}".into()),
        };
        let count = promote(&mut m, &opts, AT).unwrap();
        let f = &m.floors[0];
        assert!(count > openings);
        assert_eq!(f.rooms[0].confidence, Confidence::Probable);
        assert_eq!(f.rooms[1].confidence, Confidence::Confirmed);
        assert!(f
            .openings
            .iter()
            .all(|o| o.confidence == Confidence::Probable && o.note == format!("seen on {id}")));
        assert_eq!(m.history.last().unwrap().op, "promote");
    }

    #[test]
    fn set_edge_overrides_the_nearest_wall_only() {
        let mut m = small();
        let f = &m.floors[0];
        let (key, a, b) = {
            let (key, a, b) = &crate::validate::edge_list(f, false)[0];
            (key.clone(), f.vertices[*a], f.vertices[*b])
        };
        let mid = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
        let opts = EdgeOptions {
            floor: f.id.clone(),
            at: mid,
            kind: Some(EdgeType::Open),
            confidence: None,
        };
        assert_eq!(set_edge(&mut m, &opts, AT).unwrap(), key);
        let edges = m.floors[0].edges.as_ref().unwrap();
        assert_eq!(edges[&key].kind, Some(EdgeType::Open));
        assert_eq!(m.history.last().unwrap().op, "setEdge");
        let far = EdgeOptions {
            at: [mid[0] + 500.0, mid[1]],
            ..opts
        };
        assert!(set_edge(&mut m, &far, AT).is_err());
    }

    #[test]
    fn mark_sets_fields_and_records_it() {
        let mut m = small();
        let opts = MarkOptions {
            stacks: vec!["a02".into()],
            state: Some(State::Disputed),
            kind: Some(Kind::Hall),
            name: Some("{floor}.2".into()),
            number: Some(" {floor}.02 ".into()),
            note: Some("checked".into()),
            append_note: true,
            ..Default::default()
        };
        assert_eq!(mark(&mut m, &opts, AT).unwrap(), 1);
        let r = &m.floors[0].rooms[1];
        assert_eq!(r.number.as_deref(), Some("0.02"));
        assert!(crate::to_canonical(&m).contains(
            "\"section\": \"a\",\n          \"number\": \"0.02\",\n          \"name\": \"0.2\""
        ));
        assert_eq!(
            (r.state, r.kind, r.name.as_str(), r.note.as_str()),
            (State::Disputed, Kind::Hall, "0.2", "steep checked")
        );
        assert_eq!(m.floors[0].rooms[0].kind, Kind::Shop);
        let entry = &m.history[0];
        assert_eq!(
            (entry.op.as_str(), entry.floors.as_slice()),
            ("mark", &["0".to_owned()][..])
        );
        assert_eq!(entry.args["state"], "disputed");

        let unknown = MarkOptions {
            stacks: vec!["zz".into()],
            ..opts.clone()
        };
        assert!(mark(&mut m, &unknown, AT).is_err());
        let nothing = MarkOptions {
            stacks: vec!["a01".into()],
            ..Default::default()
        };
        assert!(mark(&mut m, &nothing, AT).is_err());
        let elsewhere = MarkOptions {
            floors: Some(vec!["9".into()]),
            ..opts
        };
        assert!(mark(&mut m, &elsewhere, AT).is_err());
    }

    #[test]
    fn add_floor_leaves_out_removed_and_excluded_stacks() {
        let mut m = small();
        let f = &mut m.floors[0];
        f.vertices.insert("v7".into(), [6.0, 6.0]);
        let mut gone = f.rooms[1].clone();
        (gone.id, gone.stack, gone.state) = ("0-a03".into(), "a03".into(), State::Removed);
        gone.outline = ["v5", "v6", "v7"].map(String::from).to_vec();
        f.rooms.push(gone);
        let opts = AddFloorOptions {
            id: "1".into(),
            level: 1,
            name: "Upper".into(),
            from: "0".into(),
            without_stacks: vec!["a02".into()],
            ..Default::default()
        };
        add_floor(&mut m, &opts, AT).unwrap();
        let upper = &m.floors[1];
        let rooms: Vec<&str> = upper.rooms.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(rooms, ["1-a01"]);
        assert_eq!(
            upper.vertices.keys().collect::<Vec<_>>(),
            ["v1", "v2", "v4", "v5"]
        );
        assert_eq!(upper.openings[0].id, "1-o01");
        assert_eq!(m.history[0].op, "add-floor");

        assert!(add_floor(&mut m, &opts, AT).is_err());
        m.retired.push("2-a01".into());
        let retired = AddFloorOptions {
            id: "2".into(),
            ..opts
        };
        assert!(add_floor(&mut m, &retired, AT).is_err());
    }
}
