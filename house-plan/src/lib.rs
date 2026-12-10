//! The `house-plan/1` building model (see the plan editor's SCHEMA.md): one JSON file per
//! building, traced along wall centre lines.
//!
//! * the types below, with unknown keys kept in `extra` so nothing a newer editor wrote is lost;
//! * [`load`], [`save`] and [`to_canonical`], byte-identical to the browser editor's writer;
//! * [`validate`]: the checks a model has to pass before it is served;
//! * [`draft`], [`mark`], [`merge`], [`split`] and the opening edits: the command line's edits;
//!   [`bundle`]: the offline editor page.
//!
//! A known key that is missing reads as its default (empty text, `false`, kind `unknown`, state
//! `existing`, confidence `unknown`, source `inferred`, status `draft`) and is written out from
//! then on. Only `section`, a room's `number`, a floor's `edges` and an underlay's `size` and `opacity` stay absent.

use std::{collections::BTreeMap, fs, io::Write, path::Path};

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

mod bundle;
mod canonical;
pub mod geometry;
mod merge;
mod openings;
mod ops;
mod split;
mod validate;

pub use bundle::bundle;
pub use canonical::{format_number, to_canonical, write_canonical};
pub use merge::{merge, MergeOptions, MergeReport};
pub use openings::{add_opening, remove_opening, set_opening, OpeningOptions, OpeningProps};
pub use ops::{
    add_floor, draft, mark, promote, set_edge, set_floor, AddFloorOptions, DraftOptions,
    EdgeOptions, FloorOptions, MarkOptions, PromoteOptions,
};
pub use split::{split, Keep, SplitOptions, SplitReport};
pub use validate::{validate, Issue, Severity};

pub const SCHEMA: &str = "house-plan/1";

/// `[x, y]` in metres.
pub type Point = [f64; 2];
/// Keys this version does not know, written back after the known ones.
pub type Extra = BTreeMap<String, Value>;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Model {
    pub schema: String,
    #[serde(default)]
    pub building: Building,
    #[serde(default)]
    pub sections: Vec<Section>,
    #[serde(default)]
    pub floors: Vec<Floor>,
    /// Room, opening and vertex IDs that were given up and are never handed out again.
    #[serde(default)]
    pub retired: Vec<String>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Building {
    pub id: String,
    pub name: String,
    pub variant: Variant,
    pub note: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Section {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Floor {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub level: i64,
    #[serde(default)]
    pub status: FloorStatus,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub underlays: Vec<Underlay>,
    #[serde(default)]
    pub vertices: BTreeMap<String, Point>,
    #[serde(default)]
    pub rooms: Vec<Room>,
    /// Overrides only, keyed `a|b` with `a < b`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edges: Option<BTreeMap<String, EdgeOverride>>,
    #[serde(default)]
    pub openings: Vec<Opening>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Underlay {
    #[serde(default)]
    pub id: String,
    /// Relative to the model file, inside its directory.
    pub image: String,
    /// Width and height in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<[f64; 2]>,
    /// Pixels to metres: `x = a*px + c*py + e`, `y = b*px + d*py + f`.
    pub transform: [f64; 6],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opacity: Option<f64>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Room {
    /// `<floor id>-<stack>`.
    pub id: String,
    pub stack: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// What the house calls the room ("2.03", "B12"), apart from its ID and name; absent
    /// without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub outline: Vec<String>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub state: State,
    #[serde(default)]
    pub confidence: Confidence,
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct EdgeOverride {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EdgeType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Opening {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: OpeningType,
    /// The centre of the opening.
    pub at: Point,
    pub width: f64,
    /// The room a door leaf swings into (a room ID of the floor), or `outside`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
    #[serde(default)]
    pub confidence: Confidence,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct HistoryEntry {
    pub at: String,
    pub op: String,
    #[serde(default)]
    pub floors: Vec<String>,
    #[serde(default = "empty_object")]
    pub args: Value,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub extra: Extra,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

/// `historic`: a trace of an old drawing; `current`: the building as it stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Variant {
    Historic,
    #[default]
    Current,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FloorStatus {
    #[default]
    Draft,
    Reviewed,
    Confirmed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Room,
    Kitchen,
    Bath,
    Hall,
    Stairs,
    Shop,
    Storage,
    Shaft,
    Passage,
    Outdoor,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Existing,
    Removed,
    Disputed,
}

/// Of shape and place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Confirmed,
    Probable,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Historic,
    #[default]
    Inferred,
    Survey,
    User,
}

/// `open`: no wall, just a boundary between two areas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeType {
    Outer,
    Bearing,
    Partition,
    Open,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OpeningType {
    Door,
    Window,
    Passage,
}

/// One of the format's names (`"stairs"`, `"unknown"`, …) as its enum.
pub fn parse_name<T: DeserializeOwned>(name: &str) -> Result<T> {
    serde_json::from_value(Value::String(name.to_owned())).map_err(|e| anyhow::anyhow!("{e}"))
}

/// The enum as the format writes it.
pub fn name_of<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

/// Adds given-up IDs to `retired`, each once.
pub(crate) fn retire(retired: &mut Vec<String>, ids: impl IntoIterator<Item = String>) {
    for id in ids {
        if !retired.contains(&id) {
            retired.push(id);
        }
    }
}

/// The editor's ID allocation: one past the highest number after `prefix` among `seen` (in use
/// or retired), at least `width` digits, skipping what `taken` refuses.
fn next_free<'a>(
    seen: impl IntoIterator<Item = &'a str>,
    prefix: &str,
    mut width: usize,
    taken: impl Fn(&str) -> bool,
) -> String {
    let mut max = 0u64;
    for s in seen {
        let Some(digits) = s.strip_prefix(prefix) else {
            continue;
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            max = max.max(digits.parse().unwrap_or(0));
            width = width.max(digits.len());
        }
    }
    loop {
        max += 1;
        let id = format!("{prefix}{max:0width$}");
        if !taken(&id) {
            return id;
        }
    }
}

/// A vertex ID no floor uses and that was never retired (`v001`, …).
pub(crate) fn next_vertex_id(model: &Model) -> String {
    let seen = model
        .retired
        .iter()
        .chain(model.floors.iter().flat_map(|f| f.vertices.keys()));
    next_free(seen.map(String::as_str), "v", 3, |id| {
        model.retired.iter().any(|r| r == id)
            || model.floors.iter().any(|f| f.vertices.contains_key(id))
    })
}

/// The next `<floor>-oNN` that is neither in use nor retired.
pub(crate) fn next_opening_id(model: &Model, floor: &str) -> String {
    let all = || model.floors.iter().flat_map(|f| &f.openings).map(|o| &o.id);
    let seen = model.retired.iter().chain(all());
    next_free(seen.map(String::as_str), &format!("{floor}-o"), 2, |id| {
        model.retired.iter().any(|r| r == id) || all().any(|o| o == id)
    })
}

/// Reads a model, refusing anything that is not `house-plan/1`.
pub fn parse(text: &str) -> Result<Model> {
    #[derive(Deserialize)]
    struct Head {
        schema: Option<Value>,
    }
    let head: Head = serde_json::from_str(text).context("not a JSON object")?;
    match head.schema {
        Some(Value::String(s)) if s == SCHEMA => {}
        other => bail!(
            "not a {SCHEMA} model (schema {})",
            other.unwrap_or(Value::Null)
        ),
    }
    serde_json::from_str(text).context("not a valid house-plan/1 model")
}

pub fn load(path: &Path) -> Result<Model> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text).with_context(|| path.display().to_string())
}

/// Writes the canonical form, replacing the file in one step (a temporary file, then a rename).
pub fn save(path: &Path, model: &Model) -> Result<()> {
    let tmp = path.with_file_name(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("model")
    ));
    fs::write(&tmp, to_canonical(model)).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

/// Writes the canonical form to a file that must not exist yet.
pub fn save_new(path: &Path, model: &Model) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
    file.write_all(to_canonical(model).as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Two rooms side by side on floor `0`, a window on the outer wall.
    pub(crate) const SMALL: &str = r#"{
  "schema": "house-plan/1",
  "building": { "id": "t", "name": "Test", "variant": "historic", "note": "" },
  "sections": [ { "id": "a", "name": "Front" } ],
  "floors": [ {
    "id": "0", "name": "Ground", "level": 0, "status": "draft", "note": "",
    "underlays": [ { "id": "u", "image": "u/scan.png", "transform": [0.00423, 0, 0, 0.00423, -1.5, 2], "opacity": 0.4 } ],
    "vertices": { "v1": [0, 0], "v2": [4, 0], "v3": [8, 0], "v4": [0, 3], "v5": [4, 3], "v6": [8, 3] },
    "rooms": [
      { "id": "0-a01", "stack": "a01", "section": "a", "name": "Shop", "kind": "shop",
        "outline": ["v1", "v2", "v5", "v4"], "private": false, "state": "existing",
        "confidence": "probable", "source": "historic", "note": "" },
      { "id": "0-a02", "stack": "a02", "section": "a", "name": "Stairs", "kind": "stairs",
        "outline": ["v2", "v3", "v6", "v5"], "private": false, "state": "existing",
        "confidence": "probable", "source": "historic", "note": "steep" }
    ],
    "edges": { "v1|v2": { "type": "bearing", "confidence": "confirmed" } },
    "openings": [ { "id": "0-o01", "type": "window", "at": [2, 0], "width": 1.2, "confidence": "probable", "note": "" } ]
  } ],
  "history": []
}"#;

    pub(crate) fn small() -> Model {
        parse(SMALL).unwrap()
    }

    #[test]
    fn load_and_save_are_canonical_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.json");
        let text = SMALL.replace(
            r#""note": "steep" }"#,
            r#""note": "steep", "zeta": 1, "alpha": { "y": [4.12549, 2.0], "b": "ä" } }"#,
        );
        fs::write(&path, text).unwrap();
        let first = load(&path).unwrap();
        save(&path, &first).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        save(&path, &load(&path).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
        // Unknown keys come after the known ones, alphabetically; non-ASCII stays as is.
        assert!(written.contains(
            "\"note\": \"steep\",\n          \"alpha\": {\n            \"b\": \"ä\",\n            \"y\": [\n              4.125,\n              2\n"
        ));
        assert!(written.contains("\"zeta\": 1\n"));
        assert!(written.contains("\"retired\": [],\n  \"history\": []\n}\n"));
    }

    #[test]
    fn foreign_schemas_are_refused() {
        assert!(parse(r#"{"schema": "house-plan/2"}"#).is_err());
        assert!(parse(r#"{"floors": []}"#).is_err());
        assert!(parse(&SMALL.replace("\"shop\"", "\"garage\"")).is_err());
    }

    /// The editor's demo building, if the plan editor sits next to this crate: read at run time
    /// only, so the crate does not depend on it.
    #[test]
    fn the_editors_demo_validates_and_round_trips() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../plan-editor/demo/demo-building.json");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let model = parse(&text).unwrap();
        let errors: Vec<_> = validate(&model)
            .into_iter()
            .filter(|i| i.severity == Severity::Error)
            .collect();
        assert!(errors.is_empty(), "{errors:#?}");
        // Until the editor writes `retired`, the canonical form adds the empty list.
        let expected = if text.contains("\n  \"retired\": ") {
            text
        } else {
            text.replace("\n  \"history\": ", "\n  \"retired\": [],\n  \"history\": ")
        };
        assert_eq!(to_canonical(&model), expected);
    }
}
