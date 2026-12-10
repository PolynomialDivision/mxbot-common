//! `house-plan`: check, format, bundle, draft and edit `house-plan/1` models.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{bail, Context, Result};
use house_plan::{
    add_floor, add_opening, draft, load, mark, merge, parse_name, promote, remove_opening, save,
    save_new, set_edge, set_floor, set_opening, split, to_canonical, validate, AddFloorOptions,
    DraftOptions, EdgeOptions, FloorOptions, Keep, MarkOptions, MergeOptions, OpeningOptions,
    OpeningProps, Point, PromoteOptions, Severity, SplitOptions,
};

const USAGE: &str = "usage:
  house-plan validate MODEL.json
  house-plan fmt MODEL.json [--check]
  house-plan bundle MODEL.json --editor DIR -o OUT.html
  house-plan draft SOURCE.json OUT.json --levels 1,2,… [--names \"A,B,…\"] [--ground-name NAME]
        [--ground-only STACK,…] [--ground-note TEXT]
        [--upper-note TEXT] [--note TEXT] [--underlay-prefix PATH]
        [--carried-name-note \"…{name}…\"] [--source-note \"…{note}…\"]
  house-plan mark MODEL.json --stacks s01,s02 [--floors 0,1|all] [--state S] [--confidence C]
        [--kind K] [--source S] [--name N] [--number N] [--note TEXT] [--append-note]
        ({floor} in --name, --number and --note stands for each floor's ID; --number \"\" clears it)
  house-plan promote MODEL.json --from C --to C [--floors 0,1|all] [--opening-note TEXT]
        (every room, wall and opening with confidence --from on those floors)
  house-plan edge MODEL.json --floor F --at X,Y [--type outer|bearing|partition|open] [--confidence C]
        (the wall nearest to the point)
  house-plan merge MODEL.json --stacks A,B[,C…] [--floors 0,1|all] [--source S] [--note TEXT]
  house-plan split MODEL.json --stack S --from X,Y --to X,Y --new-stack ID [--floors 0,1|all]
        [--keep left|right|largest] [--edge-type T] [--confidence C] [--source S] [--note TEXT]
        (left/right as seen from --from towards --to on the drawing, y downwards;
         --edge-type and --confidence go on the new wall, --source on both pieces)
  house-plan opening add MODEL.json --floor F --type door|window|passage --at X,Y --width W
        [--into ROOM|outside] [--confidence C] [--note TEXT]
  house-plan opening set MODEL.json --id ID [--type T] [--width W] [--into ROOM|outside|\"\"]
        [--confidence C] [--note TEXT]
        (--into: the room a door leaf swings into)
  house-plan opening remove MODEL.json --id ID
  house-plan add-floor MODEL.json --id ID --level N --name NAME --from FLOOR [--note TEXT]
        [--only-stacks STACK,…|--without-stacks STACK,…]
        [--carried-name-note \"…{name}…\"] [--source-note \"…{note}…\"]
  house-plan floor MODEL.json --id ID [--name N] [--status S] [--note TEXT]";

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// Positional arguments and `--option value` pairs; `flags` take no value.
struct Args {
    positional: Vec<String>,
    options: BTreeMap<String, String>,
}

impl Args {
    fn parse(raw: &[String], values: &[&str], flags: &[&str], positional: usize) -> Result<Args> {
        let mut args = Args {
            positional: Vec::new(),
            options: BTreeMap::new(),
        };
        let mut it = raw.iter();
        while let Some(arg) = it.next() {
            let name = arg.as_str();
            if flags.contains(&name) {
                args.options.insert(name.into(), String::new());
            } else if values.contains(&name) {
                let value = it.next().with_context(|| format!("{name} needs a value"))?;
                args.options.insert(name.into(), value.clone());
            } else if name.starts_with('-') && name.len() > 1 {
                bail!("unknown option {name}\n{USAGE}");
            } else {
                args.positional.push(arg.clone());
            }
        }
        if args.positional.len() != positional {
            bail!("expected {positional} file argument(s)\n{USAGE}");
        }
        Ok(args)
    }

    fn get(&self, name: &str) -> Option<String> {
        self.options.get(name).cloned()
    }

    fn has(&self, name: &str) -> bool {
        self.options.contains_key(name)
    }

    fn list(&self, name: &str) -> Option<Vec<String>> {
        self.options
            .get(name)
            .map(|v| v.split(',').map(|s| s.trim().to_owned()).collect())
    }

    /// One of the format's names (`--state disputed`).
    fn name<T: serde::de::DeserializeOwned>(&self, option: &str) -> Result<Option<T>> {
        self.options
            .get(option)
            .map(|s| parse_name(s))
            .transpose()
            .with_context(|| option.to_owned())
    }

    fn path(&self, i: usize) -> &Path {
        Path::new(&self.positional[i])
    }

    fn number(&self, name: &str) -> Result<Option<f64>> {
        self.options
            .get(name)
            .map(|v| {
                v.trim()
                    .parse()
                    .with_context(|| format!("{name} {v:?} is not a number"))
            })
            .transpose()
    }

    /// `X,Y`.
    fn point(&self, name: &str) -> Result<Point> {
        let v = self
            .get(name)
            .with_context(|| format!("{name} X,Y is required"))?;
        let parts: Vec<f64> = v
            .split(',')
            .map(|s| s.trim().parse())
            .collect::<Result<_, _>>()
            .with_context(|| format!("{name} {v:?} is not X,Y"))?;
        match parts[..] {
            [x, y] => Ok([x, y]),
            _ => bail!("{name} {v:?} is not X,Y"),
        }
    }
}

fn run(raw: Vec<String>) -> Result<bool> {
    let Some((command, rest)) = raw.split_first() else {
        bail!("{USAGE}");
    };
    match command.as_str() {
        "validate" => {
            let args = Args::parse(rest, &[], &[], 1)?;
            let issues = validate(&load(args.path(0))?);
            for issue in &issues {
                println!("{issue}");
            }
            let errors = issues
                .iter()
                .filter(|i| i.severity == Severity::Error)
                .count();
            println!("{errors} error(s), {} warning(s)", issues.len() - errors);
            Ok(errors == 0)
        }
        "fmt" => {
            let args = Args::parse(rest, &[], &["--check"], 1)?;
            let path = args.path(0);
            let text =
                fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            let canonical = to_canonical(&load(path)?);
            if canonical == text {
                return Ok(true);
            }
            if args.has("--check") {
                println!("{} is not in canonical form", path.display());
                return Ok(false);
            }
            fs::write(path, canonical).with_context(|| format!("writing {}", path.display()))?;
            println!("formatted {}", path.display());
            Ok(true)
        }
        "bundle" => {
            let args = Args::parse(rest, &["--editor", "-o"], &[], 1)?;
            let editor = args.get("--editor").context("--editor DIR is required")?;
            let out = PathBuf::from(args.get("-o").context("-o OUT.html is required")?);
            let page = house_plan::bundle(args.path(0), Path::new(&editor))?;
            fs::write(&out, &page).with_context(|| format!("writing {}", out.display()))?;
            println!("wrote {} ({} KiB)", out.display(), page.len() / 1024);
            Ok(true)
        }
        "draft" => {
            let values = [
                "--levels",
                "--names",
                "--ground-name",
                "--ground-only",
                "--ground-note",
                "--upper-note",
                "--note",
                "--underlay-prefix",
                "--carried-name-note",
                "--source-note",
            ];
            let args = Args::parse(rest, &values, &[], 2)?;
            let (source, out) = (args.path(0), args.path(1));
            if out.exists() {
                bail!("{} exists already; draft does not overwrite", out.display());
            }
            let levels = args
                .list("--levels")
                .context("--levels is required")?
                .iter()
                .map(|l| {
                    l.parse()
                        .with_context(|| format!("level {l:?} is not an integer"))
                })
                .collect::<Result<_>>()?;
            let opts = DraftOptions {
                levels,
                names: args.list("--names").unwrap_or_default(),
                ground_name: args.get("--ground-name"),
                ground_only: args.list("--ground-only").unwrap_or_default(),
                ground_note: args.get("--ground-note"),
                upper_note: args.get("--upper-note"),
                note: args.get("--note"),
                underlay_prefix: args.get("--underlay-prefix"),
                carried_name_note: args.get("--carried-name-note"),
                source_note: args.get("--source-note"),
                source: source
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            };
            let model = draft(&load(source)?, &opts, &now())?;
            save_new(out, &model)?;
            println!("wrote {} ({} floors)", out.display(), model.floors.len());
            Ok(true)
        }
        "mark" => {
            let values = [
                "--stacks",
                "--floors",
                "--state",
                "--confidence",
                "--kind",
                "--source",
                "--name",
                "--number",
                "--note",
            ];
            let args = Args::parse(rest, &values, &["--append-note"], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let opts = MarkOptions {
                stacks: args.list("--stacks").context("--stacks is required")?,
                floors: args.list("--floors").filter(|f| f != &["all"]),
                state: args.name("--state")?,
                confidence: args.name("--confidence")?,
                kind: args.name("--kind")?,
                source: args.name("--source")?,
                name: args.get("--name"),
                number: args.get("--number"),
                note: args.get("--note"),
                append_note: args.has("--append-note"),
            };
            let count = mark(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!("marked {count} room(s) in {}", path.display());
            Ok(true)
        }
        "promote" => {
            let values = ["--floors", "--from", "--to", "--opening-note"];
            let args = Args::parse(rest, &values, &[], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let opts = PromoteOptions {
                floors: args.list("--floors").filter(|f| f != &["all"]),
                from: args.name("--from")?.context("--from is required")?,
                to: args.name("--to")?.context("--to is required")?,
                opening_note: args.get("--opening-note"),
            };
            let count = promote(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!("promoted {count} element(s) in {}", path.display());
            Ok(true)
        }
        "edge" => {
            let args = Args::parse(rest, &["--floor", "--at", "--type", "--confidence"], &[], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let opts = EdgeOptions {
                floor: args.get("--floor").context("--floor is required")?,
                at: args.point("--at")?,
                kind: args.name("--type")?,
                confidence: args.name("--confidence")?,
            };
            let key = set_edge(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!("set wall {key} on floor {}", opts.floor);
            Ok(true)
        }
        "merge" => {
            let values = ["--stacks", "--floors", "--source", "--note"];
            let args = Args::parse(rest, &values, &[], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let opts = MergeOptions {
                stacks: args.list("--stacks").context("--stacks is required")?,
                floors: args.list("--floors").filter(|f| f != &["all"]),
                source: args.name("--source")?,
                note: args.get("--note").unwrap_or_default(),
            };
            let report = merge(&mut model, &opts, &now())?;
            for (floor, reason) in &report.skipped {
                println!("floor {floor} skipped: {reason}");
            }
            if report.done.is_empty() {
                println!("no floor merged; {} left as it was", path.display());
                return Ok(false);
            }
            save(path, &model)?;
            println!(
                "merged on floor(s) {}; retired {}",
                report.done.join(", "),
                report.retired.join(", ")
            );
            Ok(true)
        }
        "split" => {
            let values = [
                "--stack",
                "--floors",
                "--from",
                "--to",
                "--new-stack",
                "--keep",
                "--edge-type",
                "--confidence",
                "--source",
                "--note",
            ];
            let args = Args::parse(rest, &values, &[], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let keep = match args.get("--keep").as_deref() {
                None | Some("largest") => Keep::Largest,
                Some("left") => Keep::Left,
                Some("right") => Keep::Right,
                Some(other) => bail!("--keep {other:?}: expected left, right or largest"),
            };
            let opts = SplitOptions {
                stack: args.get("--stack").context("--stack is required")?,
                floors: args.list("--floors").filter(|f| f != &["all"]),
                from: args.point("--from")?,
                to: args.point("--to")?,
                new_stack: args.get("--new-stack").context("--new-stack is required")?,
                keep,
                edge_type: args.name("--edge-type")?,
                confidence: args.name("--confidence")?,
                source: args.name("--source")?,
                note: args.get("--note").unwrap_or_default(),
            };
            let report = split(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!(
                "split on floor(s) {}; new room(s) {}; new vertices {}",
                report.floors.join(", "),
                report.rooms.join(", "),
                if report.created.is_empty() {
                    "none".to_owned()
                } else {
                    report.created.join(", ")
                }
            );
            Ok(true)
        }
        "opening" => {
            let Some((action, rest)) = rest.split_first() else {
                bail!("opening add|set|remove …\n{USAGE}");
            };
            let fields = ["--type", "--width", "--into", "--confidence", "--note"];
            match action.as_str() {
                "add" => {
                    let values = [&["--floor", "--at"][..], &fields].concat();
                    let args = Args::parse(rest, &values, &[], 1)?;
                    let path = args.path(0);
                    let mut model = load(path)?;
                    let opts = OpeningOptions {
                        floor: args.get("--floor").context("--floor is required")?,
                        kind: args.name("--type")?.context("--type is required")?,
                        at: args.point("--at")?,
                        width: args.number("--width")?.context("--width is required")?,
                        into: args.get("--into"),
                        confidence: args.name("--confidence")?,
                        note: args.get("--note").unwrap_or_default(),
                    };
                    let id = add_opening(&mut model, &opts, &now())?;
                    save(path, &model)?;
                    let o = model
                        .floors
                        .iter()
                        .flat_map(|f| &f.openings)
                        .find(|o| o.id == id);
                    let at = o.map(|o| o.at).unwrap_or(opts.at);
                    println!("added {id} at ({}, {})", at[0], at[1]);
                    Ok(true)
                }
                "set" => {
                    let values = [&["--id"][..], &fields].concat();
                    let args = Args::parse(rest, &values, &[], 1)?;
                    let path = args.path(0);
                    let mut model = load(path)?;
                    let id = args.get("--id").context("--id is required")?;
                    let props = OpeningProps {
                        kind: args.name("--type")?,
                        width: args.number("--width")?,
                        into: args.get("--into"),
                        confidence: args.name("--confidence")?,
                        note: args.get("--note"),
                    };
                    set_opening(&mut model, &id, &props, &now())?;
                    save(path, &model)?;
                    println!("updated {id}");
                    Ok(true)
                }
                "remove" => {
                    let args = Args::parse(rest, &["--id"], &[], 1)?;
                    let path = args.path(0);
                    let mut model = load(path)?;
                    let id = args.get("--id").context("--id is required")?;
                    let floor = remove_opening(&mut model, &id, &now())?;
                    save(path, &model)?;
                    println!("removed {id} from floor {floor}; retired");
                    Ok(true)
                }
                other => bail!("unknown opening action {other:?}\n{USAGE}"),
            }
        }
        "add-floor" => {
            let values = [
                "--id",
                "--level",
                "--name",
                "--from",
                "--note",
                "--only-stacks",
                "--without-stacks",
                "--carried-name-note",
                "--source-note",
            ];
            let args = Args::parse(rest, &values, &[], 1)?;
            if args.has("--only-stacks") && args.has("--without-stacks") {
                bail!("--only-stacks and --without-stacks exclude each other");
            }
            let path = args.path(0);
            let mut model = load(path)?;
            let level = args.get("--level").context("--level is required")?;
            let opts = AddFloorOptions {
                id: args.get("--id").context("--id is required")?,
                level: level
                    .parse()
                    .with_context(|| format!("level {level:?} is not an integer"))?,
                name: args.get("--name").context("--name is required")?,
                from: args.get("--from").context("--from is required")?,
                note: args.get("--note"),
                only_stacks: args.list("--only-stacks"),
                without_stacks: args.list("--without-stacks").unwrap_or_default(),
                carried_name_note: args.get("--carried-name-note"),
                source_note: args.get("--source-note"),
            };
            add_floor(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!("added floor {} to {}", opts.id, path.display());
            Ok(true)
        }
        "floor" => {
            let args = Args::parse(rest, &["--id", "--name", "--status", "--note"], &[], 1)?;
            let path = args.path(0);
            let mut model = load(path)?;
            let opts = FloorOptions {
                id: args.get("--id").context("--id is required")?,
                name: args.get("--name"),
                status: args.name("--status")?,
                note: args.get("--note"),
            };
            set_floor(&mut model, &opts, &now())?;
            save(path, &model)?;
            println!("updated floor {} in {}", opts.id, path.display());
            Ok(true)
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(true)
        }
        other => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

/// UTC, whole seconds, as the editor writes it.
fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
