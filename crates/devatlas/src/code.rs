use crate::{
    catalog::TEXT_LIMIT,
    extract::{Anchor, Extraction, Input},
    linux,
    worker::Error,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tree_sitter::{
    Language, Node, Parser, Query, QueryCursor, QueryCursorOptions, StreamingIterator,
};

const SYMBOL_LIMIT: usize = 512;

const PYTHON: &str = "function_definition class_definition import_statement import_from_statement";
const RUST: &str = "function_item struct_item enum_item trait_item type_item mod_item const_item static_item use_declaration";
const JS: &str = "function_declaration generator_function_declaration method_definition class_declaration import_statement variable_declarator";
const TS: &str = "function_declaration method_definition class_declaration interface_declaration enum_declaration type_alias_declaration import_statement variable_declarator";
const GO: &str =
    "function_declaration method_declaration type_spec const_spec var_spec import_spec";
const C: &str = "function_definition declaration type_definition struct_specifier enum_specifier preproc_include";
const CPP: &str = "function_definition declaration type_definition struct_specifier class_specifier enum_specifier namespace_definition alias_declaration preproc_include";

fn grammar(path: &Path) -> Option<(Language, &'static str)> {
    use tree_sitter_typescript::{LANGUAGE_TSX, LANGUAGE_TYPESCRIPT};
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "py" => (tree_sitter_python::LANGUAGE.into(), PYTHON),
            "rs" => (tree_sitter_rust::LANGUAGE.into(), RUST),
            "js" | "jsx" | "mjs" | "cjs" => (tree_sitter_javascript::LANGUAGE.into(), JS),
            "ts" => (LANGUAGE_TYPESCRIPT.into(), TS),
            "tsx" => (LANGUAGE_TSX.into(), TS),
            "go" => (tree_sitter_go::LANGUAGE.into(), GO),
            "c" | "h" => (tree_sitter_c::LANGUAGE.into(), C),
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => (tree_sitter_cpp::LANGUAGE.into(), CPP),
            _ => return None,
        },
    )
}

pub(crate) fn supported(path: &Path) -> bool {
    grammar(path).is_some()
}

pub(crate) fn extract(path: &Path, input: &Input<'_>) -> Result<Extraction, Error> {
    let bytes = linux::read_bounded(input.file, TEXT_LIMIT).map_err(|_| Error::Decode)?;
    if bytes.len() > TEXT_LIMIT {
        return Err(Error::OutputLimit);
    }
    let source = std::str::from_utf8(&bytes).map_err(|_| Error::Decode)?;
    if source.contains('\0') || source.contains("PRIVATE KEY-----") {
        return Err(Error::Unavailable);
    }
    parse(path, source, input.cancelled)
}

fn parse(path: &Path, source: &str, cancelled: &dyn Fn() -> bool) -> Result<Extraction, Error> {
    let (language, declarations) = grammar(path).ok_or(Error::Unavailable)?;
    let query = declarations
        .split_whitespace()
        .map(|node| format!("({node})"))
        .collect::<Vec<_>>();
    let query = Query::new(&language, &format!("[{}] @declaration", query.join(" ")))
        .map_err(|_| Error::Unavailable)?;
    let mut parser = Parser::new();
    parser
        .set_language(&language)
        .map_err(|_| Error::Unavailable)?;
    let parse_deadline = Instant::now() + Duration::from_millis(220);
    let mut stop = |_: &tree_sitter::ParseState| cancelled() || Instant::now() >= parse_deadline;
    let tree = parser
        .parse_with_options(
            &mut |offset, _| source.as_bytes().get(offset..).unwrap_or_default(),
            None,
            Some(tree_sitter::ParseOptions::new().progress_callback(&mut stop)),
        )
        .ok_or(Error::Deadline)?;
    let mut cursor = QueryCursor::new();
    cursor.set_match_limit(256);
    let mut stop =
        |_: &tree_sitter::QueryCursorState| cancelled() || Instant::now() >= parse_deadline;
    let mut matches = cursor.matches_with_options(
        &query,
        tree.root_node(),
        source.as_bytes(),
        QueryCursorOptions::new().progress_callback(&mut stop),
    );
    let mut output = Extraction::default();
    output.partial = tree.root_node().has_error();
    let mut seen = std::collections::HashSet::new();
    while let Some(item) = matches.next() {
        if output.chunks.len() >= SYMBOL_LIMIT {
            output.partial = true;
            break;
        }
        let node = item.captures[0].node;
        if node.has_error() {
            continue;
        }
        if node.kind() == "variable_declarator"
            && !node.child_by_field_name("value").is_some_and(|n| {
                matches!(n.kind(), "arrow_function" | "function_expression" | "class")
            })
        {
            continue;
        }
        let import = node.kind().starts_with("import")
            || matches!(node.kind(), "use_declaration" | "preproc_include");
        let part = if import {
            node.child_by_field_name("module_name")
                .or_else(|| node.child_by_field_name("source"))
                .or_else(|| node.child_by_field_name("path"))
                .or_else(|| node.child_by_field_name("argument"))
                .or_else(|| node.child_by_field_name("name"))
                .or_else(|| node.named_child(0))
        } else {
            declaration_name(node)
        };
        let Some(part) = part else { continue };
        let Some(name) = source.get(part.byte_range()) else {
            continue;
        };
        let name = name.trim_matches(['"', '\'', '<', '>']);
        if name.is_empty() || name.len() > 240 || !seen.insert((part.start_byte(), name)) {
            continue;
        }
        let end = node
            .child_by_field_name("body")
            .map_or(node.end_byte(), |n| n.start_byte())
            .min(node.start_byte() + 2048);
        let signature = source[node.start_byte()..source.floor_char_boundary(end)].trim();
        let point = part.start_position();
        let end_point = node.end_position();
        output.push(
            signature,
            Anchor {
                kind: if import { "import" } else { "symbol" }.into(),
                symbol: name.into(),
                line: (point.row + 1) as u32,
                column: (point.column + 1) as u32,
                end_line: (end_point.row + 1) as u32,
                end_column: (end_point.column + 1) as u32,
                ..Anchor::default()
            },
        );
    }
    output.partial |= cursor.did_exceed_match_limit() || Instant::now() >= parse_deadline;
    if cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(output)
}

fn declaration_name(mut node: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..20 {
        if let Some(name) = node.child_by_field_name("name") {
            return Some(name);
        }
        if matches!(
            node.kind(),
            "identifier" | "field_identifier" | "type_identifier" | "operator_name"
        ) {
            return Some(node);
        }
        node = node.child_by_field_name("declarator")?;
    }
    None
}

/// Resolve imports against the current approved tree so file edits and rule
/// changes take effect even before another enrichment pass.
pub(crate) fn dependency(
    directory: &std::fs::File,
    source: &Path,
    name: &str,
) -> (&'static str, Option<std::path::PathBuf>) {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    let parent = source.parent().unwrap_or_else(|| Path::new(""));
    let mut candidates = Vec::new();
    match ext {
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" if name.starts_with('.') => {
            let path = parent.join(name);
            candidates.push(path.clone());
            for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs"] {
                candidates.push(path.with_extension(ext));
                candidates.push(path.join(format!("index.{ext}")));
            }
        }
        "go" => {
            let path = parent
                .ancestors()
                .find_map(|prefix| go_manifest(directory, prefix, name));
            return (
                if path.is_some() {
                    "resolved"
                } else {
                    "unresolved"
                },
                path,
            );
        }
        "py" => {
            let mut prefix = Path::new("");
            let dots = name.bytes().take_while(|&b| b == b'.').count();
            if dots != 0 {
                prefix = parent;
                for _ in 1..dots {
                    let Some(up) = prefix.parent() else {
                        return ("unresolved", None);
                    };
                    prefix = up;
                }
            }
            let module = name[dots..].replace('.', "/");
            let path = prefix.join(module);
            candidates.extend([path.with_extension("py"), path.join("__init__.py")]);
        }
        "rs" => {
            let (prefix, name) = if let Some(name) = name.strip_prefix("crate::") {
                (Path::new("src"), name)
            } else if let Some(name) = name.strip_prefix("super::") {
                (parent.parent().unwrap_or_else(|| Path::new("")), name)
            } else {
                (parent, name.strip_prefix("self::").unwrap_or(name))
            };
            let module = name.split("::").next().unwrap_or_default();
            let path = prefix.join(module);
            candidates.extend([path.with_extension("rs"), path.join("mod.rs")]);
        }
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => {
            candidates.extend([parent.join(name), Path::new("include").join(name)]);
        }
        _ => return ("unresolved", None),
    }
    let mut matches = std::collections::BTreeSet::new();
    for candidate in candidates {
        let Some(candidate) = relative_path(&candidate) else {
            continue;
        };
        if !matches!(crate::policy::path_allowed(directory, &candidate), Ok(true)) {
            continue;
        }
        if linux::open_beneath(directory, &candidate, false)
            .and_then(|f| linux::readable(&f))
            .is_ok()
        {
            matches.insert(candidate);
        }
    }
    match matches.len() {
        0 => ("unresolved", None),
        1 => ("resolved", matches.pop_first()),
        _ => ("ambiguous", None),
    }
}

fn relative_path(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut relative = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => relative.push(name),
            Component::ParentDir if relative.pop() => {}
            _ => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

pub(crate) fn go_manifest(
    directory: &std::fs::File,
    base: &Path,
    import: &str,
) -> Option<std::path::PathBuf> {
    let manifest = base.join("go.mod");
    if !crate::policy::path_allowed(directory, &manifest).ok()? {
        return None;
    }
    let file = linux::open_beneath(directory, &manifest, false).ok()?;
    let bytes = linux::read_bounded(&file, 16 * 1024).ok()?;
    if bytes.len() > 16 * 1024 {
        return None;
    }
    let module = std::str::from_utf8(&bytes)
        .ok()?
        .lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "module").then(|| words.next()).flatten()
        })?
        .trim_matches('"');
    let path = if module == import {
        base.to_owned()
    } else {
        let suffix = import.strip_prefix(module)?.strip_prefix('/')?;
        base.join(relative_path(Path::new(suffix))?)
    };
    if !path.as_os_str().is_empty()
        && !crate::policy::path_allowed_as(directory, &path, true).ok()?
    {
        return None;
    }
    let directory_fd = linux::open_beneath(directory, &path, true).ok()?;
    let has_go = std::fs::read_dir(linux::fd_path(&directory_fd))
        .ok()?
        .take(64)
        .flatten()
        .any(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && Path::new(&entry.file_name())
                    .extension()
                    .is_some_and(|ext| ext == "go")
                && crate::policy::path_allowed(directory, &path.join(entry.file_name()))
                    .unwrap_or(false)
        });
    has_go.then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_grammars_find_definitions_and_imports() {
        let examples = [
            ("py", "import context\ndef stable():\n    pass"),
            ("rs", "use crate::context; fn stable() {}"),
            ("js", "import x from './context'; function stable() {}"),
            ("ts", "import x from './context'; interface stable {}"),
            (
                "tsx",
                "import x from './context'; const stable = () => <div />;",
            ),
            ("go", "package p\nimport \"context\"\nfunc stable() {}"),
            ("c", "#include \"context.h\"\nvoid stable(void) {}"),
            ("cpp", "#include \"context.h\"\nclass stable {};"),
        ];
        for (ext, source) in examples {
            let value = parse(&Path::new("fixture").with_extension(ext), source, &|| false)
                .unwrap_or_else(|err| panic!("{ext}: {err:?}"));
            assert!(
                value
                    .chunks
                    .iter()
                    .any(|(_, anchor)| anchor.symbol == "stable" && anchor.kind == "symbol"),
                "{ext}: {:?}",
                value.chunks
            );
            assert!(value.chunks.iter().any(|(_, anchor)| anchor.symbol.contains("context") && anchor.kind == "import"), "{ext}: {:?}", value.chunks);
        }
    }
}
