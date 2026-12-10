//! Adding, changing and removing doors, windows and passages, as the editor's `opAddOpening`,
//! `opSetOpening` and `opDeleteOpening` do.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};

use crate::{
    geometry::project,
    name_of, next_opening_id, retire,
    validate::{nearest_edge, OPENING_MAX_DISTANCE},
    Confidence, HistoryEntry, Model, Opening, OpeningType, Point,
};

#[derive(Clone, Debug)]
pub struct OpeningOptions {
    pub floor: String,
    pub kind: OpeningType,
    /// Snapped onto the nearest wall, which must be at most 0.4 m away.
    pub at: Point,
    pub width: f64,
    /// The room a door swings into, or `outside`.
    pub into: Option<String>,
    /// Default `probable`, as in the editor.
    pub confidence: Option<Confidence>,
    pub note: String,
}

/// Fields to change; `None` leaves one as it is.
#[derive(Clone, Debug, Default)]
pub struct OpeningProps {
    pub kind: Option<OpeningType>,
    pub width: Option<f64>,
    /// `Some("")` clears it.
    pub into: Option<String>,
    pub confidence: Option<Confidence>,
    pub note: Option<String>,
}

fn r3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Adds an opening with the next free `<floor>-oNN` ID and returns that ID.
pub fn add_opening(model: &mut Model, opts: &OpeningOptions, at: &str) -> Result<String> {
    ensure!(
        opts.width.is_finite() && opts.width > 0.0,
        "width {} is not positive",
        opts.width
    );
    let id = next_opening_id(model, &opts.floor);
    let f = model
        .floors
        .iter_mut()
        .find(|f| f.id == opts.floor)
        .with_context(|| format!("no floor {}", opts.floor))?;
    let [x, y] = opts.at;
    let Some((key, d)) = nearest_edge(f, opts.at, false) else {
        bail!("floor {} has no walls", f.id);
    };
    ensure!(
        d <= OPENING_MAX_DISTANCE,
        "({x}, {y}) is {d:.2} m from the nearest wall of floor {} (at most {OPENING_MAX_DISTANCE} m)",
        f.id
    );
    let (a, b) = key.split_once('|').expect("edge keys are a|b");
    let (pa, pb) = (f.vertices[a], f.vertices[b]);
    let t = project(opts.at, pa, pb).0.clamp(0.0, 1.0);
    let snapped = [
        r3(pa[0] + (pb[0] - pa[0]) * t),
        r3(pa[1] + (pb[1] - pa[1]) * t),
    ];
    let width = r3(opts.width);
    f.openings.push(Opening {
        id: id.clone(),
        kind: opts.kind,
        at: snapped,
        width,
        into: opts.into.clone().filter(|v| !v.is_empty()),
        confidence: opts.confidence.unwrap_or(Confidence::Probable),
        note: opts.note.clone(),
        extra: Default::default(),
    });
    let floor = f.id.clone();
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "addOpening".into(),
        floors: vec![floor],
        args: json!({ "id": id, "type": name_of(&opts.kind), "at": snapped, "width": width }),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(id)
}

/// Changes the given fields of an opening.
pub fn set_opening(model: &mut Model, id: &str, props: &OpeningProps, at: &str) -> Result<()> {
    let mut args = Map::new();
    if let Some(v) = props.kind {
        args.insert("type".into(), name_of(&v).into());
    }
    if let Some(v) = props.width {
        ensure!(v.is_finite() && v > 0.0, "width {v} is not positive");
        args.insert("width".into(), json!(r3(v)));
    }
    if let Some(v) = &props.into {
        args.insert("into".into(), v.clone().into());
    }
    if let Some(v) = props.confidence {
        args.insert("confidence".into(), name_of(&v).into());
    }
    if let Some(v) = &props.note {
        args.insert("note".into(), v.clone().into());
    }
    ensure!(
        !args.is_empty(),
        "nothing to set (type, width, into, confidence or note)"
    );
    let (floor, o) = model
        .floors
        .iter_mut()
        .find_map(|f| {
            let o = f.openings.iter_mut().find(|o| o.id == id)?;
            Some((f.id.clone(), o))
        })
        .with_context(|| format!("no opening {id}"))?;
    if let Some(v) = props.kind {
        o.kind = v;
    }
    if let Some(v) = props.width {
        o.width = r3(v);
    }
    if let Some(v) = &props.into {
        o.into = Some(v.clone()).filter(|v| !v.is_empty());
    }
    if let Some(v) = props.confidence {
        o.confidence = v;
    }
    if let Some(v) = &props.note {
        o.note = v.clone();
    }
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "setOpening".into(),
        floors: vec![floor],
        args: json!({ "id": id, "props": Value::Object(args) }),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(())
}

/// Removes an opening and retires its ID; returns the floor it was on.
pub fn remove_opening(model: &mut Model, id: &str, at: &str) -> Result<String> {
    let f = model
        .floors
        .iter_mut()
        .find(|f| f.openings.iter().any(|o| o.id == id))
        .with_context(|| format!("no opening {id}"))?;
    f.openings.retain(|o| o.id != id);
    let floor = f.id.clone();
    retire(&mut model.retired, [id.to_owned()]);
    model.history.push(HistoryEntry {
        at: at.to_owned(),
        op: "deleteOpening".into(),
        floors: vec![floor.clone()],
        args: json!({ "id": id }),
        note: String::new(),
        extra: Default::default(),
    });
    Ok(floor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tests::small, validate, Severity};

    const AT: &str = "2026-12-10T12:00:00Z";

    fn door(at: Point) -> OpeningOptions {
        OpeningOptions {
            floor: "0".into(),
            kind: OpeningType::Door,
            at,
            width: 0.9,
            into: None,
            confidence: None,
            note: "n".into(),
        }
    }

    #[test]
    fn a_door_swings_into_a_room_of_its_floor() {
        let mut m = small();
        let room = m.floors[0].rooms[0].id.clone();
        let opts = OpeningOptions {
            into: Some(room.clone()),
            ..door([4.1, 1.5])
        };
        let id = add_opening(&mut m, &opts, AT).unwrap();
        assert_eq!(m.floors[0].openings.last().unwrap().into, Some(room));
        assert!(crate::validate(&m)
            .iter()
            .all(|i| i.severity != crate::Severity::Error));
        let props = OpeningProps {
            into: Some("nowhere".into()),
            ..Default::default()
        };
        set_opening(&mut m, &id, &props, AT).unwrap();
        assert!(crate::validate(&m)
            .iter()
            .any(|i| i.severity == crate::Severity::Error));
        let props = OpeningProps {
            into: Some(String::new()),
            ..Default::default()
        };
        set_opening(&mut m, &id, &props, AT).unwrap();
        assert_eq!(m.floors[0].openings.last().unwrap().into, None);
    }
    #[test]
    fn add_snaps_to_the_wall_and_never_reuses_a_retired_id() {
        let mut m = small();
        m.retired.push("0-o02".into());
        let id = add_opening(&mut m, &door([4.1, 1.5]), AT).unwrap();
        assert_eq!(id, "0-o03");
        let o = &m.floors[0].openings[1];
        assert_eq!((o.at, o.confidence), ([4.0, 1.5], Confidence::Probable));
        let e = add_opening(&mut m, &door([2.0, 1.5]), AT).unwrap_err();
        assert!(
            e.to_string().contains("1.50 m from the nearest wall"),
            "{e}"
        );
        assert!(add_opening(
            &mut m,
            &OpeningOptions {
                floor: "9".into(),
                ..door([4.0, 1.5])
            },
            AT
        )
        .is_err());
        assert!(validate(&m).iter().all(|i| i.severity != Severity::Error));
        assert_eq!(m.history.len(), 1);
    }

    #[test]
    fn set_and_remove() {
        let mut m = small();
        let props = OpeningProps {
            note: Some("moved".into()),
            width: Some(1.0),
            ..Default::default()
        };
        set_opening(&mut m, "0-o01", &props, AT).unwrap();
        assert_eq!(
            (
                m.floors[0].openings[0].note.as_str(),
                m.floors[0].openings[0].width
            ),
            ("moved", 1.0)
        );
        assert_eq!(remove_opening(&mut m, "0-o01", AT).unwrap(), "0");
        assert!(m.floors[0].openings.is_empty());
        assert_eq!(m.retired, ["0-o01"]);
        assert!(remove_opening(&mut m, "0-o01", AT).is_err());
        assert_eq!(add_opening(&mut m, &door([4.0, 1.0]), AT).unwrap(), "0-o02");
        let ops: Vec<&str> = m.history.iter().map(|h| h.op.as_str()).collect();
        assert_eq!(ops, ["setOpening", "deleteOpening", "addOpening"]);
    }
}
