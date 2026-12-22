//! Writes the Markdown configuration reference from `src/config.rs`: its
//! structs and enums, their doc comments, and the defaults the code applies.
//!
//! Run: `cargo run --quiet --example config_docs > docs-site/src/configuration.md`

#[allow(dead_code)]
#[path = "../src/config.rs"]
mod config;

use std::collections::BTreeMap;
use std::fmt::Write;

const SRC: &str = include_str!("../src/config.rs");

struct Field {
    key: String,
    ty: String,
    doc: String,
    optional: bool,
}

#[derive(Default)]
struct Item {
    doc: String,
    fields: Vec<Field>,
    variants: Vec<String>,
}

fn quoted(attrs: &[String], key: &str) -> Option<String> {
    attrs.iter().find_map(|a| {
        let (_, rest) = a.split_once(&format!("{key} = \""))?;
        Some(rest.split_once('"')?.0.to_string())
    })
}

fn variant_name(v: &str, rule: Option<&str>) -> String {
    match rule {
        Some("lowercase") => v.to_lowercase(),
        Some("snake_case") => {
            let mut out = String::new();
            for (i, c) in v.chars().enumerate() {
                if c.is_uppercase() && i > 0 {
                    out.push('_');
                }
                out.extend(c.to_lowercase());
            }
            out
        }
        _ => v.to_string(),
    }
}

/// Top-level `pub struct` and `pub enum` items, read line by line: rustfmt's
/// layout (one field per line, `}` in column 0) is what makes this enough.
fn parse() -> BTreeMap<String, Item> {
    let mut items = BTreeMap::new();
    let (mut doc, mut attrs) = (Vec::<String>::new(), Vec::<String>::new());
    let mut open: Option<(String, Item, bool, Option<String>, bool)> = None;
    for line in SRC.lines() {
        let t = line.trim();
        if let Some(d) = t.strip_prefix("///") {
            doc.push(d.trim().to_string());
            continue;
        }
        if t.starts_with("#[") {
            attrs.push(t.to_string());
            continue;
        }
        if let Some((_, item, is_enum, rule, default_all)) = open.as_mut() {
            if line == "}" {
                let (name, item, ..) = open.take().unwrap();
                items.insert(name, item);
            } else if *is_enum && line.starts_with("    ") && !line.starts_with("     ") {
                let v = t.split([',', ' ', '(', '{']).next().unwrap_or("");
                if v.starts_with(|c: char| c.is_ascii_uppercase()) {
                    let name = quoted(&attrs, "rename")
                        .unwrap_or_else(|| variant_name(v, rule.as_deref()));
                    item.variants.push(name);
                }
            } else if let Some((key, ty)) = t
                .strip_prefix("pub ")
                .and_then(|r| r.trim_end_matches(',').split_once(": "))
            {
                if !attrs.iter().any(|a| a.contains("skip")) {
                    item.fields.push(Field {
                        key: quoted(&attrs, "rename")
                            .unwrap_or_else(|| key.trim_start_matches("r#").to_string()),
                        ty: ty.to_string(),
                        doc: doc.join(" "),
                        optional: *default_all
                            || ty.starts_with("Option<")
                            || attrs.iter().any(|a| a.contains("default")),
                    });
                }
            }
        } else if let Some((kind, name)) = t.strip_suffix(" {").and_then(|h| {
            h.strip_prefix("pub struct ")
                .map(|n| (false, n))
                .or_else(|| h.strip_prefix("pub enum ").map(|n| (true, n)))
        }) {
            let item = Item {
                doc: doc.join(" "),
                ..Default::default()
            };
            let default_all = attrs.iter().any(|a| a.starts_with("#[serde(default"));
            open = Some((
                name.to_string(),
                item,
                kind,
                quoted(&attrs, "rename_all"),
                default_all,
            ));
        }
        doc.clear();
        attrs.clear();
    }
    items
}

enum Shape {
    One,
    Opt,
    List,
    Map,
}

fn unwrap(ty: &str) -> (Shape, &str) {
    let inner = |p: &str| ty.strip_prefix(p).and_then(|r| r.strip_suffix('>'));
    if let Some(i) = inner("Option<") {
        (Shape::Opt, i)
    } else if let Some(i) = inner("Vec<") {
        (Shape::List, i)
    } else if let Some(i) =
        inner("std::collections::BTreeMap<String, ").or_else(|| inner("BTreeMap<String, "))
    {
        (Shape::Map, i)
    } else {
        (Shape::One, ty)
    }
}

fn leaf_type(items: &BTreeMap<String, Item>, ty: &str) -> String {
    let (shape, inner) = unwrap(ty);
    let base = match items.get(inner) {
        Some(e) if !e.variants.is_empty() => e
            .variants
            .iter()
            .map(|v| format!("`\"{v}\"`"))
            .collect::<Vec<_>>()
            .join(" \\| "),
        _ => match inner {
            "String" => "string".into(),
            "bool" => "bool".into(),
            "PathBuf" => "path".into(),
            "Dur" | "Duration" | "humantime::Duration" => "duration (`\"30s\"`)".into(),
            t if t.starts_with('u') || t.starts_with('i') || t.starts_with('f') => "number".into(),
            t => format!("`{t}`"),
        },
    };
    match shape {
        Shape::List => format!("array of {base}"),
        Shape::Map => format!("table of name → {base}"),
        _ => base,
    }
}

/// humantime prints 90 days as "2months 29days 2h 52m 48s"; the reference
/// shows it as written in a config file, "90d".
fn whole_unit(v: &str) -> String {
    let secs = humantime::parse_duration(v)
        .expect("a default duration parses")
        .as_secs();
    let (n, unit) = [(86400, "d"), (3600, "h"), (60, "m"), (1, "s")]
        .into_iter()
        .find(|(n, _)| secs > 0 && secs.is_multiple_of(*n))
        .unwrap_or((1, "s"));
    format!("{}{unit}", secs / n)
}

fn cell(s: &str) -> String {
    s.replace('|', "\\|")
}

fn section(
    items: &BTreeMap<String, Item>,
    name: &str,
    header: &str,
    field_doc: &str,
    defaults: Option<&toml::Value>,
    out: &mut String,
) {
    let item = &items[name];
    let mut nested = Vec::new();
    match header {
        "" => writeln!(out, "## Top level\n").unwrap(),
        h => writeln!(out, "## `{h}`\n").unwrap(),
    }
    let doc = if item.doc.is_empty() {
        field_doc
    } else {
        &item.doc
    };
    if !doc.is_empty() {
        writeln!(out, "{doc}\n").unwrap();
    }
    let mut rows = String::new();
    let path = header.trim_matches(['[', ']']);
    let child = |k: &str| {
        if path.is_empty() {
            k.to_string()
        } else {
            format!("{path}.{k}")
        }
    };
    for f in &item.fields {
        let (shape, inner) = unwrap(&f.ty);
        if items.get(inner).is_some_and(|i| !i.fields.is_empty()) {
            let (h, d) = match shape {
                Shape::List => (format!("[[{}]]", child(&f.key)), None),
                Shape::Map => (format!("[{}.<name>]", child(&f.key)), None),
                _ => (
                    format!("[{}]", child(&f.key)),
                    defaults.and_then(|d| d.get(&f.key)),
                ),
            };
            nested.push((inner, h, d, &f.doc));
            continue;
        }
        let default = match defaults.and_then(|d| d.get(&f.key)) {
            Some(toml::Value::String(v)) if unwrap(&f.ty).1 == "Dur" => {
                format!("`\"{}\"`", whole_unit(v))
            }
            Some(v) => format!("`{v}`"),
            None if defaults.is_some() => "unset".into(),
            None if f.optional => "optional".into(),
            None => "required".into(),
        };
        writeln!(
            rows,
            "| `{}` | {} | {} | {} |",
            f.key,
            leaf_type(items, &f.ty),
            cell(&default),
            cell(&f.doc)
        )
        .unwrap();
    }
    if !rows.is_empty() {
        writeln!(
            out,
            "| Key | Type | Default | Description |\n|---|---|---|---|\n{rows}"
        )
        .unwrap();
    }
    for (inner, h, d, doc) in nested {
        section(items, inner, &h, doc, d, out);
    }
}

fn main() {
    let items = parse();
    let defaults =
        toml::Value::try_from(toml::from_str::<config::Config>("").expect("an empty config loads"))
            .unwrap();
    let mut out = String::from(
        "# Configuration reference\n\n<!-- Generated by `cargo run --example config_docs`. Do not edit by hand. -->\n\n\
         Curlew reads one TOML file: `--config <path>`, else `$XDG_CONFIG_HOME/curlew/curlew.toml` \
         (`$HOME/.config` when unset), else `/etc/curlew/curlew.toml`. Every key below is optional unless \
         its default says *required*; an unknown key is an error. `curlew config check` validates a file \
         without contacting a backend.\n\n",
    );
    section(&items, "Config", "", "", Some(&defaults), &mut out);
    print!("{out}");
}
