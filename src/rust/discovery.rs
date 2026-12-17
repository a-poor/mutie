use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use tree_sitter::{Node, Parser};

use crate::{
    cancellation::Cancellation,
    mutation::{Mutation, Operator, Scope, SourceFile},
};

#[path = "assignment.rs"]
mod assignment;
pub(crate) use assignment::valid_replacement as valid_assignment_replacement;
#[path = "number.rs"]
mod number;
pub(crate) use number::valid_replacement as valid_number_replacement;
#[path = "string.rs"]
mod string;
pub(crate) use string::valid_replacement as valid_string_replacement;

#[derive(Debug)]
pub struct Discovery {
    pub mutations: Vec<Mutation>,
    pub exclusions: Vec<String>,
}

#[cfg(test)]
pub fn discover(
    root: &Path,
    entries: &[PathBuf],
    scope: &Scope,
    cancellation: &Cancellation,
) -> Result<Discovery> {
    discover_packages(root, entries, &[], &[], scope, cancellation)
}

pub fn discover_packages(
    root: &Path,
    entries: &[PathBuf],
    packages: &[PathBuf],
    build_scripts: &[PathBuf],
    scope: &Scope,
    cancellation: &Cancellation,
) -> Result<Discovery> {
    let mut walker = Walker {
        packages,
        build_scripts,
        root,
        scope,
        cancellation,
        parser: Parser::new(),
        visited: BTreeSet::new(),
        mutations: Vec::new(),
        exclusions: BTreeSet::new(),
    };
    walker
        .parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())?;
    for entry in entries {
        walker.file(entry, true)?;
    }
    walker.mutations.sort_by(|a, b| {
        (
            &a.file.path,
            a.range.start,
            a.operator,
            std::cmp::Reverse(a.range.end),
        )
            .cmp(&(
                &b.file.path,
                b.range.start,
                b.operator,
                std::cmp::Reverse(b.range.end),
            ))
    });
    walker.mutations.dedup_by(|a, b| {
        a.file.path == b.file.path && a.range == b.range && a.operator == b.operator
    });
    Ok(Discovery {
        mutations: walker.mutations,
        exclusions: walker.exclusions.into_iter().collect(),
    })
}

struct Walker<'a> {
    packages: &'a [PathBuf],
    build_scripts: &'a [PathBuf],
    root: &'a Path,
    scope: &'a Scope,
    cancellation: &'a Cancellation,
    parser: Parser,
    // The same file can be both a crate root and a module; child-module paths
    // differ in those contexts. Mutations are deduplicated after traversal.
    visited: BTreeSet<(PathBuf, bool)>,
    mutations: Vec<Mutation>,
    exclusions: BTreeSet<String>,
}

impl Walker<'_> {
    fn exclude(&mut self, file: &Path, reason: &str) {
        self.exclusions
            .insert(format!("{}: {reason}", file.display()));
    }

    fn file(&mut self, path: &Path, entry: bool) -> Result<()> {
        self.cancellation.check()?;
        let path = super::project::inside(self.root, &self.root.join(path))?;
        if self.build_scripts.contains(&path) {
            self.exclude(
                &path,
                "project build script (including shared production imports)",
            );
            return Ok(());
        }
        ensure!(self.visited.len() < 10_000, "too many Rust module files");
        if !self.visited.insert((path.clone(), entry)) {
            return Ok(());
        }
        let mut parent = path.parent();
        while let Some(directory) = parent {
            if !directory.as_os_str().is_empty()
                && self.root.join(directory).join("Cargo.toml").is_file()
                && !self.packages.iter().any(|package| package == directory)
            {
                self.exclude(&path, "nested Cargo package");
                return Ok(());
            }
            parent = directory.parent();
        }
        let source = fs::read_to_string(self.root.join(&path))
            .with_context(|| format!("reading Rust source {}", path.display()))?;
        if source
            .lines()
            .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with("//"))
            .any(|line| line.contains("@generated"))
        {
            self.exclude(&path, "generated source");
            return Ok(());
        }
        let tree = self
            .parser
            .parse(&source, None)
            .context("Rust parser did not return a tree")?;
        if tree.root_node().has_error() {
            // The pinned grammar can lag rustc. Skipping a module is reported;
            // skipping a crate root would silently hide the entire target.
            ensure!(!entry, "could not parse {} as Rust", path.display());
            self.exclude(
                &path,
                "unparseable by Mutie's Rust grammar (including its child modules)",
            );
            return Ok(());
        }
        let file = Arc::new(SourceFile {
            path: path.clone(),
            fingerprint: format!("sha256:{:x}", Sha256::digest(source.as_bytes())),
            source,
        });
        let mut module_dir = path.parent().unwrap_or(Path::new("")).to_owned();
        if !entry && path.file_name().is_some_and(|name| name != "mod.rs") {
            module_dir.push(path.file_stem().context("Rust source has no file stem")?);
        }
        self.visit(tree.root_node(), &file, &module_dir, false)
    }

    fn visit(
        &mut self,
        node: Node<'_>,
        file: &Arc<SourceFile>,
        module_dir: &Path,
        in_body: bool,
    ) -> Result<()> {
        self.cancellation.check()?;
        let mut cursor = node.walk();
        // Inner attributes apply to their containing scope. Some grammar nodes
        // (notably match arms) contain outer attributes instead of sibling ones.
        if node.named_children(&mut cursor).any(|child| {
            matches!(child.kind(), "inner_attribute_item" | "attribute_item")
                && excluded_attribute(child, &file.source)
        }) {
            // Sibling outer attributes in lists apply only to the next node.
            if !matches!(node.kind(), "source_file" | "declaration_list" | "block")
                || node.named_children(&mut node.walk()).any(|c| {
                    c.kind() == "inner_attribute_item" && excluded_attribute(c, &file.source)
                })
            {
                self.exclude(&file.path, "conditional, test-only, or remapped source");
                return Ok(());
            }
        }
        match node.kind() {
            "macro_definition" | "macro_invocation" => {
                self.exclude(&file.path, "macro tokens/expansions (including include!)");
                return Ok(());
            }
            "attribute_item"
            | "inner_attribute_item"
            | "token_tree"
            | "const_item"
            | "static_item"
            | "const_block"
            | "type_arguments"
            | "type_parameters" => return Ok(()),
            kind if kind.ends_with("_type") || kind.ends_with("_pattern") => return Ok(()),
            "function_item" => {
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, file, module_dir, true)?;
                }
                return Ok(());
            }
            "match_arm" => {
                // The grammar nests executable guards inside the pattern field.
                // Visit just the guard; the pattern itself remains excluded below.
                if let Some(condition) = node
                    .child_by_field_name("pattern")
                    .and_then(|pattern| pattern.child_by_field_name("condition"))
                {
                    self.visit(condition, file, module_dir, in_body)?;
                }
            }
            "mod_item" => {
                let name = node
                    .child_by_field_name("name")
                    .context("Rust module has no name")?;
                let name = file.source[name.byte_range()].trim_start_matches("r#");
                let child_dir = module_dir.join(name);
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, file, &child_dir, false)?;
                } else {
                    let flat = module_dir.join(format!("{name}.rs"));
                    let nested = child_dir.join("mod.rs");
                    let flat_exists = self.root.join(&flat).is_file();
                    let nested_exists = self.root.join(&nested).is_file();
                    ensure!(
                        flat_exists != nested_exists,
                        "Rust module {name} in {} has missing or ambiguous source",
                        file.path.display()
                    );
                    self.file(if flat_exists { &flat } else { &nested }, false)?;
                }
                return Ok(());
            }
            "boolean_literal" if in_body && self.scope.matches(&file.path) => {
                let original = &file.source[node.byte_range()];
                self.push(
                    file,
                    node,
                    Operator::BooleanFlip,
                    if original == "true" { "false" } else { "true" },
                );
            }
            "unary_expression" if in_body && self.scope.matches(&file.path) => {
                if let Some(replacement) = number::replacement(node, &file.source) {
                    self.push(file, node, Operator::NumberReplace, replacement);
                }
                if let Some(replacement) = negation_replacement(node, &file.source) {
                    self.push(file, node, Operator::NegationRemove, replacement);
                }
            }
            "integer_literal" | "float_literal" if in_body && self.scope.matches(&file.path) => {
                if let Some(replacement) = number::replacement(node, &file.source) {
                    self.push(file, node, Operator::NumberReplace, replacement);
                }
            }
            "string_literal" | "raw_string_literal"
                if in_body && self.scope.matches(&file.path) =>
            {
                if let Some(replacement) = string::replacement(&file.source[node.byte_range()]) {
                    self.push(file, node, Operator::StringReplace, replacement);
                }
            }
            "expression_statement" if in_body && self.scope.matches(&file.path) => {
                if removable_call(node) {
                    // An empty block is a no-op statement without introducing
                    // redundant-semicolon warnings or retaining argument effects.
                    self.push(file, node, Operator::CallRemove, "{}");
                }
                if assignment::eligible(node) {
                    self.push(file, node, Operator::AssignmentRemove, "{}");
                }
            }
            "if_expression" if in_body && self.scope.matches(&file.path) => {
                if let Some(condition) = node.child_by_field_name("condition") {
                    if matches!(
                        unwrapped_condition(condition).kind(),
                        "let_condition" | "let_chain"
                    ) {
                        self.exclude(
                            &file.path,
                            "branch forcing excludes if-let/let-chain bindings",
                        );
                    }
                    for operator in [Operator::BranchForceTrue, Operator::BranchForceFalse] {
                        if let Some(replacement) =
                            branch_replacement(operator, condition, &file.source)
                        {
                            self.push(file, condition, operator, replacement);
                        }
                    }
                }
            }
            "while_expression" if in_body && self.scope.matches(&file.path) => {
                if let Some(condition) = node.child_by_field_name("condition") {
                    if matches!(
                        unwrapped_condition(condition).kind(),
                        "let_condition" | "let_chain"
                    ) {
                        self.exclude(
                            &file.path,
                            "loop skipping excludes while-let/let-chain bindings",
                        );
                    }
                    if let Some(replacement) =
                        branch_replacement(Operator::LoopSkip, condition, &file.source)
                    {
                        self.push(file, condition, Operator::LoopSkip, replacement);
                    }
                }
            }
            "let_chain" => {
                self.exclude(
                    &file.path,
                    "let-chain connectors (ordinary boolean operands remain eligible)",
                );
            }
            "binary_expression" if in_body && self.scope.matches(&file.path) => {
                if let Some(operator) = node.child_by_field_name("operator") {
                    if matches!(&file.source[operator.byte_range()], "&&" | "||") {
                        let replacement = logical_replacement(node, &file.source);
                        self.push(file, node, Operator::LogicalSwap, replacement);
                    }
                    let inverse = match &file.source[operator.byte_range()] {
                        "==" => Some("!="),
                        "!=" => Some("=="),
                        "<" => Some(">="),
                        "<=" => Some(">"),
                        ">" => Some("<="),
                        ">=" => Some("<"),
                        _ => None,
                    };
                    if let Some(replacement) = inverse {
                        self.push(file, operator, Operator::ComparisonInvert, replacement);
                    }
                    let replacement = match &file.source[operator.byte_range()] {
                        "<" => Some("<="),
                        "<=" => Some("<"),
                        ">" => Some(">="),
                        ">=" => Some(">"),
                        _ => None,
                    };
                    if let Some(replacement) = replacement {
                        // Replace only the parsed operator: preserve operand evaluation,
                        // precedence and borrowing, including overloaded comparisons.
                        self.push(file, operator, Operator::ComparisonBoundary, replacement);
                    }
                    let replacement = match &file.source[operator.byte_range()] {
                        "+" => Some("-"),
                        "-" => Some("+"),
                        "*" if file.source[operator.end_byte()..].starts_with('/') => Some("/ "),
                        "*" => Some("/"),
                        "/" | "%" => Some("*"),
                        _ => None,
                    };
                    if let Some(replacement) = replacement {
                        // Each pair has identical precedence and associativity. A token
                        // edit retains evaluation, ownership and native trait dispatch.
                        // Separate division from an immediately following comment so
                        // the replacement cannot lex as a new line comment.
                        self.push(file, operator, Operator::ArithmeticReplace, replacement);
                    }
                }
            }
            _ => {}
        }
        let mut skip_next = false;
        for child in node.named_children(&mut node.walk()) {
            if child.is_extra() {
                continue;
            }
            if child.kind() == "attribute_item" {
                skip_next |= excluded_attribute(child, &file.source);
                continue;
            }
            if skip_next {
                self.exclude(&file.path, "conditional, test-only, or remapped source");
                skip_next = false;
                continue;
            }
            if node
                .child_by_field_name("pattern")
                .is_some_and(|p| p.id() == child.id())
                || node
                    .child_by_field_name("type")
                    .is_some_and(|p| p.id() == child.id())
                // Array repeat lengths are constant expressions, even inside bodies.
                || (node.kind() == "array_expression"
                    && node.child_by_field_name("length").is_some_and(|p| p.id() == child.id()))
            {
                continue;
            }
            self.visit(child, file, module_dir, in_body)?;
        }
        Ok(())
    }

    fn push(
        &mut self,
        file: &Arc<SourceFile>,
        node: Node<'_>,
        operator: Operator,
        replacement: impl Into<std::borrow::Cow<'static, str>>,
    ) {
        let start = node.start_position();
        let end = node.end_position();
        self.mutations.push(Mutation {
            file: Arc::clone(file),
            operator,
            range: node.byte_range(),
            replacement: replacement.into(),
            line: start.row + 1,
            column: start.column + 1,
            end_line: end.row + 1,
            end_column: end.column + 1,
        });
    }
}

fn unwrapped_condition(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        let mut cursor = node.walk();
        let child = node.named_children(&mut cursor).find(|n| !n.is_extra());
        match child {
            Some(child) => node = child,
            None => break,
        }
    }
    node
}

fn removable_call(statement: Node<'_>) -> bool {
    if statement.kind() != "expression_statement"
        || statement
            .child(statement.child_count().saturating_sub(1))
            .is_none_or(|n| n.kind() != ";")
    {
        return false;
    }
    let Some(expression) = statement
        .named_children(&mut statement.walk())
        .find(|n| !n.is_extra())
    else {
        return false;
    };
    if unwrapped_condition(expression).kind() != "call_expression" {
        return false;
    }
    // No expansion/type inference: require the whole call subtree to be visible
    // and free of suspension/error-propagation or explicit control transfers.
    let mut pending = vec![expression];
    while let Some(node) = pending.pop() {
        if matches!(
            node.kind(),
            "await_expression"
                | "try_expression"
                | "yield_expression"
                | "return_expression"
                | "break_expression"
                | "continue_expression"
                | "macro_invocation"
                | "attribute_item"
                | "inner_attribute_item"
        ) {
            return false;
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    true
}

pub fn valid_call_replacement(original: &str, replacement: &str) -> bool {
    if replacement != "{}" {
        return false;
    }
    let prefix = "fn __mutie() { ";
    let source = format!("{prefix}{original} }}");
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return false;
    }
    let Some(tree) = parser.parse(&source, None) else {
        return false;
    };
    if tree.root_node().has_error() {
        return false;
    }
    tree.root_node()
        .named_child(0)
        .and_then(|f| f.child_by_field_name("body"))
        .and_then(|b| b.named_child(0))
        .is_some_and(|statement| {
            statement.byte_range() == (prefix.len()..prefix.len() + original.len())
                && removable_call(statement)
        })
}

fn branch_replacement(operator: Operator, condition: Node<'_>, source: &str) -> Option<String> {
    if matches!(
        unwrapped_condition(condition).kind(),
        "boolean_literal" | "let_condition" | "let_chain"
    ) {
        return None;
    }
    let guard = match operator {
        Operator::BranchForceTrue => "true ||",
        Operator::BranchForceFalse | Operator::LoopSkip => "false &&",
        _ => return None,
    };
    Some(format!("{guard} ({})", &source[condition.byte_range()]))
}

pub fn valid_branch_replacement(operator: Operator, original: &str, replacement: &str) -> bool {
    if !matches!(
        operator,
        Operator::BranchForceTrue | Operator::BranchForceFalse
    ) {
        return false;
    }
    valid_condition_replacement(operator, original, replacement, "if", "if_expression")
}

pub fn valid_loop_replacement(original: &str, replacement: &str) -> bool {
    valid_condition_replacement(
        Operator::LoopSkip,
        original,
        replacement,
        "while",
        "while_expression",
    )
}

fn valid_condition_replacement(
    operator: Operator,
    original: &str,
    replacement: &str,
    keyword: &str,
    kind: &str,
) -> bool {
    let prefix = format!("fn __mutie() {{ {keyword} ");
    let source = format!("{prefix}{original} {{}} }}");
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return false;
    }
    let Some(tree) = parser.parse(&source, None) else {
        return false;
    };
    if tree.root_node().has_error() {
        return false;
    }
    let condition = tree
        .root_node()
        .named_child(0)
        .and_then(|f| f.child_by_field_name("body"))
        .and_then(|b| b.named_child(0))
        .and_then(|statement| {
            if statement.kind() == "expression_statement" {
                statement.named_child(0)
            } else {
                Some(statement)
            }
        })
        .filter(|n| n.kind() == kind)
        .and_then(|n| n.child_by_field_name("condition"));
    condition.is_some_and(|condition| {
        condition.byte_range() == (prefix.len()..prefix.len() + original.len())
            && branch_replacement(operator, condition, &source).as_deref() == Some(replacement)
    })
}

// A tuple value forces the operand into the same value context as Not, even
// beneath a borrow (`&!x`). Plain `(x)` could instead borrow the original place.
// Projecting its only field adds no trait call, clone, cast or named binding.
fn negation_replacement(node: Node<'_>, source: &str) -> Option<String> {
    let bang = node.child(0)?;
    (node.kind() == "unary_expression" && bang.kind() == "!")
        .then(|| format!("({},).0", &source[bang.end_byte()..node.end_byte()]))
}

pub fn valid_negation_replacement(original: &str, replacement: &str) -> bool {
    let prefix = "fn __mutie() { let _ = ";
    let source = format!("{prefix}{original}; }}");
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return false;
    }
    let Some(tree) = parser.parse(&source, None) else {
        return false;
    };
    if tree.root_node().has_error() {
        return false;
    }
    let value = tree
        .root_node()
        .named_child(0)
        .and_then(|function| function.child_by_field_name("body"))
        .and_then(|body| body.named_child(0))
        .and_then(|statement| statement.child_by_field_name("value"));
    value.is_some_and(|value| {
        value.byte_range() == (prefix.len()..prefix.len() + original.len())
            && negation_replacement(value, &source).as_deref() == Some(replacement)
    })
}

/// Preserve the parsed operands when swapping operators with different precedence.
/// Keep existing trivia and add parentheses only where the new precedence needs them.
fn logical_replacement(node: Node<'_>, source: &str) -> String {
    fn operator<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
        node.child_by_field_name("operator")
            .map(|op| &source[op.byte_range()])
    }
    let op = node.child_by_field_name("operator").unwrap();
    let replacement = if &source[op.byte_range()] == "&&" {
        "||"
    } else {
        "&&"
    };
    let left = node.child_by_field_name("left").unwrap();
    let right = node.child_by_field_name("right").unwrap();
    let operand = |child: Node<'_>| {
        let text = &source[child.byte_range()];
        if replacement == "&&" && operator(child, source) == Some("||") {
            format!("({text})")
        } else {
            text.to_owned()
        }
    };
    let text = format!(
        "{}{}{}{}{}",
        operand(left),
        &source[left.end_byte()..op.start_byte()],
        replacement,
        &source[op.end_byte()..right.start_byte()],
        operand(right)
    );
    if replacement == "||"
        && node.parent().is_some_and(|parent| {
            operator(parent, source) == Some("&&") || parent.kind() == "let_chain"
        })
    {
        format!("({text})")
    } else {
        text
    }
}

fn excluded_attribute(node: Node<'_>, source: &str) -> bool {
    let Some(attribute) = node.named_child(0) else {
        return false;
    };
    let Some(name) = attribute.named_child(0) else {
        return false;
    };
    let name = &source[name.byte_range()];
    matches!(name, "cfg" | "cfg_attr" | "test" | "path") || name.ends_with("::test")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(root: &Path, include: &[String]) -> Result<Discovery> {
        discover(
            root,
            &[PathBuf::from("src/main.rs")],
            &Scope::new(include, &[])?,
            &Cancellation::default(),
        )
    }

    #[test]
    fn multiple_roots_visit_shared_modules_once_and_keep_stable_ids() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("src/lib.rs"),
            "mod shared; pub fn library() -> bool { true }\n#[cfg(test)] mod tests { fn ignored() -> bool { false } }",
        )?;
        fs::write(
            root.join("src/main.rs"),
            "mod shared; fn main() { let _ = false; }",
        )?;
        fs::write(
            root.join("src/shared.rs"),
            "pub fn shared() -> bool { true }",
        )?;
        let entries = [PathBuf::from("src/lib.rs"), PathBuf::from("src/main.rs")];
        let found = discover(
            &root,
            &entries,
            &Scope::new(&[], &[])?,
            &Cancellation::default(),
        )?;
        assert_eq!(found.mutations.len(), 3);
        assert_eq!(
            found
                .mutations
                .iter()
                .map(|m| m.file.path.clone())
                .collect::<Vec<_>>(),
            [
                PathBuf::from("src/lib.rs"),
                PathBuf::from("src/main.rs"),
                PathBuf::from("src/shared.rs")
            ]
        );
        let reversed = discover(
            &root,
            &[entries[1].clone(), entries[0].clone()],
            &Scope::new(&[], &[])?,
            &Cancellation::default(),
        )?;
        assert_eq!(
            found
                .mutations
                .iter()
                .map(|m| (&m.file.path, &m.range))
                .collect::<Vec<_>>(),
            reversed
                .mutations
                .iter()
                .map(|m| (&m.file.path, &m.range))
                .collect::<Vec<_>>()
        );
        let filtered = discover(
            &root,
            &entries,
            &Scope::new(&["src/shared.rs".into()], &[])?,
            &Cancellation::default(),
        )?;
        assert_eq!(filtered.mutations.len(), 1);
        Ok(())
    }

    #[test]
    fn shared_root_and_module_resolve_both_child_module_contexts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir_all(root.join("src/shared"))?;
        fs::write(root.join("src/main.rs"), "mod shared; fn main() {}")?;
        fs::write(
            root.join("src/shared.rs"),
            "mod child; pub fn shared() -> bool { true }",
        )?;
        fs::write(
            root.join("src/child.rs"),
            "fn root_child() -> bool { true }",
        )?;
        fs::write(
            root.join("src/shared/child.rs"),
            "fn module_child() -> bool { false }",
        )?;
        let found = discover(
            &root,
            &["src/main.rs".into(), "src/shared.rs".into()],
            &Scope::new(&[], &[])?,
            &Cancellation::default(),
        )?;
        assert_eq!(found.mutations.len(), 3);
        Ok(())
    }

    #[test]
    fn fixture_discovers_production_boolean_and_numeric_literals() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rust")
            .canonicalize()?;
        let mut found = scan(&root, &[])?;
        assert_eq!(found.mutations.len(), 5, "{:?}", found.mutations);
        let numeric = found
            .mutations
            .iter()
            .filter(|m| m.operator == Operator::NumberReplace)
            .collect::<Vec<_>>();
        assert_eq!(
            numeric.iter().map(|m| m.original()).collect::<Vec<_>>(),
            ["1", "2"]
        );
        assert!(
            numeric
                .iter()
                .all(|m| m.file.path == Path::new("src/main.rs") && m.replacement == "0")
        );
        found
            .mutations
            .retain(|m| m.operator == Operator::BooleanFlip);
        assert!(found.mutations.iter().all(
            |m| m.file.path == Path::new("src/flags.rs") && m.operator == Operator::BooleanFlip
        ));
        assert_eq!(
            found
                .mutations
                .iter()
                .map(Mutation::original)
                .collect::<Vec<_>>(),
            ["true", "false", "true"]
        );
        assert!(
            found
                .exclusions
                .iter()
                .any(|reason| reason.contains("generated source"))
        );
        assert!(
            found
                .exclusions
                .iter()
                .any(|reason| reason.contains("macro tokens"))
        );
        assert_eq!(scan(&root, &["src/main.rs".into()])?.mutations.len(), 2);
        assert_eq!(scan(&root, &["src/flags.rs".into()])?.mutations.len(), 3);
        Ok(())
    }

    #[test]
    fn unparseable_modules_are_reported_but_crate_roots_stay_fatal() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let root = temp.path();
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("src/main.rs"),
            "mod broken;\nfn main() { let included = true; }\n",
        )?;
        fs::write(root.join("src/broken.rs"), "fn unfinished( {")?;
        let found = scan(root, &[])?;
        assert_eq!(found.mutations.len(), 1);
        assert_eq!(found.mutations[0].file.path, Path::new("src/main.rs"));
        assert!(
            found
                .exclusions
                .iter()
                .any(|reason| reason.starts_with("src/broken.rs: unparseable"))
        );
        fs::write(root.join("src/main.rs"), "fn unfinished( {")?;
        assert!(
            scan(root, &[])
                .unwrap_err()
                .to_string()
                .contains("could not parse src/main.rs")
        );
        Ok(())
    }

    #[test]
    fn respects_attributes_patterns_constants_and_nested_module_resolution() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let root = temp.path();
        fs::create_dir_all(root.join("src/nested"))?;
        fs::write(
            root.join("src/main.rs"),
            r#"
#[cfg(any())]
// Comments must not consume the preceding attribute.
mod missing;
#[path = "elsewhere.rs"] mod remapped;
#[cfg_attr(unix, allow(dead_code))] fn conditional() -> bool { true }
#[test] fn test_without_cfg() { let expected = true; }
#[tokio::test] async fn async_test() { let expected = true; }
const FLAG: bool = true;
static OTHER: bool = false;
mod nested { mod leaf; }
fn main() {
    #[cfg(unix)] let skipped = true;
    let included = false;
    const LOCAL: bool = true;
    assert_eq!(included, true);
    match included {
        #[cfg(unix)] true => false,
        false => { let answer = true; },
        _ => {},
    }
}
"#,
        )?;
        fs::write(
            root.join("src/nested/leaf.rs"),
            "// π\npub fn flag() -> bool { false }\n",
        )?;
        fs::write(root.join("src/orphan.rs"), "this is not valid rust")?;
        let found = scan(root, &[])?;
        assert_eq!(found.mutations.len(), 3, "{:?}", found.mutations);
        assert_eq!(
            found
                .mutations
                .iter()
                .map(Mutation::original)
                .collect::<Vec<_>>(),
            ["false", "true", "false"]
        );
        assert_eq!(
            found.mutations[2].file.path,
            Path::new("src/nested/leaf.rs")
        );
        let original = fs::read_to_string(root.join("src/nested/leaf.rs"))?;
        assert!(
            found.mutations[2]
                .diff()
                .contains("+pub fn flag() -> bool { true }")
        );
        found.mutations[2].apply(root)?;
        assert!(fs::read_to_string(root.join("src/nested/leaf.rs"))?.contains("{ true }"));
        assert!(found.mutations[2].apply(root).is_err());
        fs::write(root.join("src/nested/leaf.rs"), original)?;
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_modules_and_skips_file_level_conditions() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let root = temp.path();
        fs::create_dir_all(root.join("src/child"))?;
        fs::write(root.join("src/main.rs"), "mod child; fn main() {}")?;
        fs::write(
            root.join("src/child.rs"),
            "#![cfg(unix)]\nfn flag() -> bool { true }",
        )?;
        assert!(scan(root, &[])?.mutations.is_empty());
        fs::write(root.join("src/child/mod.rs"), "fn flag() -> bool { false }")?;
        assert!(
            scan(root, &[])
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        Ok(())
    }

    #[test]
    fn logical_swaps_preserve_grouping_trivia_and_let_chain_bindings() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        fs::create_dir(temp.path().join("src"))?;
        let source = r#"
fn f(a: bool, b: bool, c: bool, value: Option<bool>) {
    let ands = a /* left */ && b && c;
    let ors = a || b /* right */ || c;
    let refs = &&a;
    let bits = a & b | c;
    if a && b && let Some(x) = value { let y = x || c; }
    while let Some(x) = value && (a && b) { break; }
    match value { Some(x) if x && c => (), _ => () }
    let closure = || a || b;
    assert!(a && b);
    const CONST: bool = true && false;
    let constant = const { true || false };
    #[cfg(unix)] let skipped = a && b;
}
#[test] fn excluded() { let x = true || false; }
"#;
        fs::write(temp.path().join("src/main.rs"), source)?;
        let found = scan(temp.path(), &[])?;
        let logical: Vec<_> = found
            .mutations
            .iter()
            .filter(|m| m.operator == Operator::LogicalSwap)
            .collect();
        let replacements: Vec<_> = logical.iter().map(|m| m.replacement.as_ref()).collect();
        assert_eq!(
            replacements,
            [
                "a /* left */ && b || c",
                "(a /* left */ || b)",
                "(a || b) /* right */ && c",
                "a && b",
                "(a || b)",
                "x && c",
                "a || b",
                "x || c",
                "a && b",
            ]
        );
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
        for m in logical {
            m.apply(temp.path())?;
            let changed = fs::read_to_string(temp.path().join("src/main.rs"))?;
            assert!(
                !parser
                    .parse(&changed, None)
                    .unwrap()
                    .root_node()
                    .has_error(),
                "{changed}"
            );
            assert_eq!(&changed[..m.range.start], &source[..m.range.start]);
            assert_eq!(
                &changed[m.range.start + m.replacement.len()..],
                &source[m.range.end..]
            );
            fs::write(temp.path().join("src/main.rs"), source)?;
        }
        assert!(
            found
                .exclusions
                .iter()
                .any(|e| e.contains("let-chain connectors"))
        );
        Ok(())
    }

    #[test]
    fn comparison_boundaries_edit_only_ordering_tokens_in_function_bodies() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let root = temp.path();
        fs::create_dir(root.join("src"))?;
        let source = "fn compare<T: PartialOrd>(a: T, b: T) -> bool {\r\n\
            let π = || a /* < */ < b;\r\n\
            let pairs = (a<=b, a > b, a>=b);\r\n\
            let nested = (a < b) <= (a > b);\r\n\
            let equal = a == b || a != b;\r\n\
            let shifts = (1 << 2, 8 >> 1);\r\n\
            let generic = Vec::<Vec<u8>>::new();\r\n\
            let text = \"a <= b\";\r\n\
            let ranges = (0..=3, 0..3);\r\n\
            a >= b\r\n\
        }";
        fs::write(root.join("src/main.rs"), source)?;
        let mut found = scan(root, &[])?;
        found
            .mutations
            .retain(|m| m.operator == Operator::ComparisonBoundary);
        let edits = found
            .mutations
            .iter()
            .map(|m| (m.original(), m.replacement.as_ref()))
            .collect::<Vec<_>>();
        assert_eq!(
            edits,
            [
                ("<", "<="),
                ("<=", "<"),
                (">", ">="),
                (">=", ">"),
                ("<", "<="),
                ("<=", "<"),
                (">", ">="),
                (">=", ">")
            ]
        );
        for mutation in &found.mutations {
            assert_eq!(mutation.operator, Operator::ComparisonBoundary);
            let prefix = &source[..mutation.range.start];
            assert_eq!(
                mutation.line,
                prefix.bytes().filter(|b| *b == b'\n').count() + 1
            );
            assert_eq!(
                mutation.column,
                prefix.rsplit('\n').next().unwrap().len() + 1
            );
            assert_eq!(mutation.end_line, mutation.line);
            assert_eq!(
                mutation.end_column,
                mutation.column + mutation.original().len()
            );
            mutation.apply(root)?;
            let changed = fs::read_to_string(root.join("src/main.rs"))?;
            assert_eq!(&changed[..mutation.range.start], prefix);
            assert_eq!(
                &changed[mutation.range.start + mutation.replacement.len()..],
                &source[mutation.range.end..]
            );
            fs::write(root.join("src/main.rs"), source)?;
        }
        assert!(
            found
                .mutations
                .last()
                .unwrap()
                .diff()
                .contains("\\ No newline at end of file")
        );
        assert!(scan(root, &["src/other.rs".into()])?.mutations.is_empty());
        Ok(())
    }

    #[test]
    fn comparison_boundaries_respect_excluded_source_and_const_contexts() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
        let root = temp.path();
        fs::create_dir(root.join("src"))?;
        fs::write(
            root.join("src/main.rs"),
            r#"
#[cfg(test)] mod tests { fn compare() { let x = 1 < 2; } }
#[cfg(any())] mod missing;
#[path = "missing.rs"] mod remapped;
#[test] fn test() { let x = 1 <= 2; }
#[tokio::test] async fn async_test() { let x = 1 > 2; }
#[cfg_attr(unix, allow(dead_code))] fn conditional() { let x = 1 >= 2; }
macro_rules! compare { () => { 1 < 2 }; }
const FLAG: bool = 1 < 2;
static OTHER: bool = 1 > 2;
mod generated;
mod nested { pub fn compare(a: i32, b: i32) -> bool { a <= b } }
fn main() {
    #[cfg(unix)] let skipped = 1 < 2;
    let constant = const { 1 < 2 };
    let typed: [u8; (1 < 2) as usize] = [0];
    let repeated = [1 < 2; (3 < 4) as usize];
    let generic = f::<{ 1 > 2 }>();
    const LOCAL: bool = 1 >= 2;
    assert!(1 < 2);
    match 1 {
        #[cfg(unix)] x if x <= 3 => (),
        x if x > 4 => (),
        _ => (),
    }
}
"#,
        )?;
        fs::write(
            root.join("src/generated.rs"),
            "// @generated\nfn f() { let x = 1 < 2; }",
        )?;
        fs::write(root.join("src/orphan.rs"), "fn f() { let x = 1 < 2; }")?;
        let found = scan(root, &[])?;
        assert_eq!(
            found
                .mutations
                .iter()
                .filter(|m| m.operator == Operator::ComparisonBoundary)
                .map(Mutation::original)
                .collect::<Vec<_>>(),
            ["<=", "<", ">"]
        );
        let excluded = discover(
            root,
            &[PathBuf::from("src/main.rs")],
            &Scope::new(&[], &["src/main.rs".into()])?,
            &Cancellation::default(),
        )?;
        assert!(excluded.mutations.is_empty());
        Ok(())
    }
}

#[cfg(test)]
#[path = "arithmetic_tests.rs"]
mod arithmetic_tests;

#[cfg(test)]
#[path = "inversion_tests.rs"]
mod inversion_tests;

#[cfg(test)]
#[path = "branch_tests.rs"]
mod branch_tests;

#[cfg(test)]
#[path = "loop_tests.rs"]
mod loop_tests;

#[cfg(test)]
#[path = "call_tests.rs"]
mod call_tests;

#[cfg(test)]
#[path = "assignment_tests.rs"]
mod assignment_tests;

#[cfg(test)]
#[path = "number_tests.rs"]
mod number_tests;

#[cfg(test)]
#[path = "string_tests.rs"]
mod string_tests;
