//! One self-contained offline page: the editor's index.html with its stylesheet and scripts
//! inlined and the model embedded, underlay images as `data:` URIs.

use std::{fs, path::Path};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{load, to_canonical, validate::image_path_problem};

const STYLESHEET: &str = r#"<link rel="stylesheet" href="plan-editor.css">"#;
/// Only for the editor's own tests; not part of a bundle.
const SELFTEST: &str = "selftest.js";

/// The page for `model_path` with the editor in `editor_dir`.
pub fn bundle(model_path: &Path, editor_dir: &Path) -> Result<String> {
    let mut model = load(model_path)?;
    let base = model_path.parent().unwrap_or(Path::new("."));
    for u in model.floors.iter_mut().flat_map(|f| &mut f.underlays) {
        if !u.image.starts_with("data:") {
            u.image = data_uri(base, &u.image)?;
        }
    }
    let json = to_canonical(&model)
        .trim_end()
        .replace("</", "<\\/")
        .replace("<!--", "\\u003c!--");
    let file_name = model_path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let embedded = format!(
        "<script type=\"application/json\" id=\"embedded-model\" data-file-name=\"{}\">{json}</script>\n",
        escape_attribute(&file_name)
    );

    let index_path = editor_dir.join("index.html");
    let index = read(&index_path)?;
    let mut page = String::with_capacity(index.len() + json.len());
    let mut embedded = Some(embedded);
    for (n, line) in index.lines().enumerate() {
        let where_ = || format!("{} line {}", index_path.display(), n + 1);
        let trimmed = line.trim();
        if trimmed == STYLESHEET {
            let css = read(&editor_dir.join("plan-editor.css"))?;
            if let Some(r) = local_reference(&css, "url(") {
                unknown("plan-editor.css", &r)?;
            }
            if css.contains("</style") {
                bail!("plan-editor.css contains '</style', which cannot be inlined");
            }
            page.push_str(&format!("<style>\n{}\n</style>\n", css.trim_end()));
        } else if let Some(src) = script_src(trimmed) {
            if let Some(model) = embedded.take() {
                page.push_str(&model);
            }
            if src == SELFTEST {
                continue;
            }
            if src.contains('/') || src.contains('\\') {
                bail!(
                    "{}: script {src:?} is not a file next to index.html",
                    where_()
                );
            }
            let code = read(&editor_dir.join(src))?;
            page.push_str(&format!(
                "<script>\n{}\n</script>\n",
                code.trim_end().replace("</script", "<\\/script")
            ));
        } else {
            for attribute in ["src=", "href=", "url("] {
                if let Some(r) = local_reference(line, attribute) {
                    unknown(&where_(), &r)?;
                }
            }
            page.push_str(line);
            page.push('\n');
        }
    }
    if embedded.is_some() {
        bail!(
            "{} has no <script src=\"…\"></script> line to embed the model before",
            index_path.display()
        );
    }
    Ok(page)
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

fn unknown(at: &str, reference: &str) -> Result<()> {
    bail!("{at}: local resource {reference:?} is not something bundle knows how to inline")
}

/// `X` of a line that is exactly `<script src="X"></script>`.
fn script_src(line: &str) -> Option<&str> {
    line.strip_prefix(r#"<script src=""#)?
        .strip_suffix(r#""></script>"#)
}

/// The first value after `attribute` that names a local file (not data:, #, or a URL).
fn local_reference(text: &str, attribute: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    lower.match_indices(attribute).find_map(|(i, _)| {
        let rest = text[i + attribute.len()..].trim_start();
        let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest);
        let end = rest.find(['"', '\'', ')', ' ', '>']).unwrap_or(rest.len());
        let value = &rest[..end];
        let remote = ["data:", "#", "http://", "https://", "mailto:"]
            .iter()
            .any(|p| value.to_ascii_lowercase().starts_with(p));
        (!value.is_empty() && !remote).then(|| value.to_owned())
    })
}

fn data_uri(base: &Path, image: &str) -> Result<String> {
    if let Some(problem) = image_path_problem(image) {
        bail!("underlay image {image:?} {problem}");
    }
    let ext = image
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => bail!("underlay image {image:?}: only png, jpg, webp and svg can be embedded"),
    };
    let path = base.join(image);
    let bytes =
        fs::read(&path).with_context(|| format!("reading underlay image {}", path.display()))?;
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

fn escape_attribute(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::SMALL;

    #[test]
    fn bundles_a_fake_editor() {
        let dir = tempfile::tempdir().unwrap();
        let (editor, data) = (dir.path().join("editor"), dir.path().join("data"));
        fs::create_dir_all(&editor).unwrap();
        fs::create_dir_all(data.join("u")).unwrap();
        let index = "<html>\n<head>\n  <link rel=\"stylesheet\" href=\"plan-editor.css\">\n</head>\n<body>\n<a href=\"#top\">x</a>\n<script src=\"core.js\"></script>\n<script src=\"selftest.js\"></script>\n</body>\n</html>\n";
        fs::write(editor.join("index.html"), index).unwrap();
        fs::write(editor.join("plan-editor.css"), "body { color: red }\n").unwrap();
        fs::write(editor.join("core.js"), "const end = '</script>';\n").unwrap();
        fs::write(data.join("u/scan.png"), [1u8, 2, 3]).unwrap();
        let model = data.join("m.json");
        fs::write(&model, SMALL.replace("\"Test\"", "\"</script> <!-- x\"")).unwrap();

        let page = bundle(&model, &editor).unwrap();
        assert!(page.contains("<style>\nbody { color: red }\n</style>\n"));
        assert!(page.contains(
            "<script type=\"application/json\" id=\"embedded-model\" data-file-name=\"m.json\">{\n"
        ));
        assert!(page.contains("\"image\": \"data:image/png;base64,AQID\""));
        assert!(page.contains("\"name\": \"<\\/script> \\u003c!-- x\""));
        assert!(
            page.contains("</script>\n<script>\nconst end = '<\\/script>';\n</script>\n</body>")
        );
        assert!(!page.contains("selftest") && !page.contains("src="));

        fs::write(
            editor.join("index.html"),
            index.replace("<a href=\"#top\">", "<img src=\"logo.png\">"),
        )
        .unwrap();
        let error = bundle(&model, &editor).unwrap_err().to_string();
        assert!(
            error.contains("line 6: local resource \"logo.png\""),
            "{error}"
        );
        fs::write(&model, SMALL.replace("u/scan.png", "u/scan.gif")).unwrap();
        assert!(bundle(&model, &editor).is_err());
    }
}
