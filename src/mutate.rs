//! Prism spans use byte offsets. Only edit original Ruby, never generated ERB glue.
use anyhow::{Context, Result, ensure};
use ruby_prism::{Location, Node, Options, Version, Visit};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::Write,
    process::{Command, Stdio},
    sync::Arc,
};

mod instrument;
mod rails;
mod rules;
pub use instrument::{ExpressionProbe, instrument, instrument_partial, instrument_with_probes};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mutation {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    pub operator: String,
    pub ignored: Option<String>,
    pub static_site: bool,
    #[serde(skip)]
    pub array_entry: Option<usize>,
    #[serde(skip)]
    entry: Option<usize>,
    #[serde(skip)]
    history: Option<Arc<[Entry]>>,
    #[serde(skip)]
    pub default_definition_line: Option<usize>,
    #[serde(skip)]
    pub inline_branch: bool,
    #[serde(skip)]
    pub probe_span: Option<std::ops::Range<usize>>,
}

// Each statement links to its predecessor. Edits in one file share the table
// so long methods do not copy a growing prefix for every mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    line: usize,
    previous: Option<usize>,
}

impl Mutation {
    /// Statements reached before this edit in the same method or block, nearest first.
    pub fn entry_lines(&self) -> impl Iterator<Item = usize> + '_ {
        let history = self.history.as_deref().unwrap_or_default();
        std::iter::successors(self.entry, move |&i| history[i].previous)
            .map(move |i| history[i].line)
    }
}

// (compiled start, template start, length), in bytes
type Region = (usize, usize, usize);

fn erb_command(root: &std::path::Path) -> Command {
    let mut ruby = Command::new("ruby");
    ruby.current_dir(root);
    if root.join("Gemfile").is_file() {
        ruby.arg("-rbundler/setup");
    }
    ruby
}

fn compile_erb(source: &str) -> Result<(String, Vec<Region>)> {
    let mut ruby = erb_command(std::path::Path::new("."))
        .args(["-e", include_str!("mutate/erb.rb")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting Action View ERB compiler")?;
    let sent = ruby.stdin.take().unwrap().write_all(source.as_bytes());
    let out = ruby.wait_with_output()?;
    ensure!(
        out.status.success(),
        "Action View ERB compilation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    sent?;
    let (compiled, regions): (String, Vec<Region>) = serde_json::from_slice(&out.stdout)?;
    for &(a, b, n) in &regions {
        ensure!(
            source.get(b..b + n).is_some() && compiled.get(a..a + n) == source.get(b..b + n),
            "unresolved ERB mapping at byte {b}"
        );
    }
    Ok((compiled, regions))
}

pub fn validate_erb(source: &str) -> Result<()> {
    compile_erb(source).map(|_| ())
}

/// Convert a span only if the complete expression belongs to a single tag.
fn template_span(regions: &[Region], start: usize, end: usize) -> Option<(usize, usize)> {
    let i = regions.partition_point(|&(a, _, _)| a <= start);
    let &(a, b, n) = regions[..i].last()?;
    (end <= a + n).then(|| (b + (start - a), b + (end - a)))
}

type TemplateProbe = (String, Vec<(usize, usize, usize)>);

/// Produce a baseline-only ERB template and compiled Ruby branch coordinates.
/// Action View prefixes the first line with the virtual path and local bindings.
/// A newline *inside* the switch isolates its column from that runtime prefix.
pub fn instrument_erb(source: &str, edits: &[(usize, &Mutation)]) -> Result<Option<TemplateProbe>> {
    if edits.is_empty() || source.contains("RMT_ACTIVE") {
        return Ok(None);
    }
    let (compiled, regions) = compile_erb(source)?;
    ensure!(
        !compiled.contains("__LINE__"),
        "cannot add ERB coverage probes without changing __LINE__"
    );
    let Some((template, mut pending)) =
        instrument::switch_source(source, &compiled, Some(&regions), edits, &mut vec![])
    else {
        return Ok(None);
    };
    let (verified, _) = compile_erb(&template)?;
    let mut markers = Vec::new();
    for (line, code) in verified.lines().enumerate() {
        let Some(value) = code.strip_prefix("::ENV['RMT_ACTIVE'] == '") else {
            continue;
        };
        let (id, _) = value.split_once("' ? ").context("unresolved ERB probe")?;
        let index = id.parse()?;
        ensure!(pending.remove(&index), "ambiguous ERB probe {index}");
        markers.push((index, line + 1, 0));
    }
    ensure!(
        pending.is_empty(),
        "some ERB probes could not be mapped to compiled Ruby"
    );
    Ok(Some((template, markers)))
}

pub fn generate(path: &str, source: &str, rails: bool) -> Result<Vec<Mutation>> {
    generate_with_options(path, source, rails, Version::CRuby4_0)
}

pub fn generate_with_options(
    path: &str,
    source: &str,
    rails: bool,
    version: Version,
) -> Result<Vec<Mutation>> {
    generate_filtered(path, source, rails, version, |_| Ok(()))
}

/// Apply project filters before choosing between equivalent edits.
pub fn generate_filtered(
    path: &str,
    source: &str,
    rails: bool,
    version: Version,
    select: impl FnOnce(&mut Vec<Mutation>) -> Result<()>,
) -> Result<Vec<Mutation>> {
    generate_for_coverage(path, source, rails, version, false, select)
}

pub fn generate_for_coverage(
    path: &str,
    source: &str,
    rails: bool,
    version: Version,
    collect_entries: bool,
    select: impl FnOnce(&mut Vec<Mutation>) -> Result<()>,
) -> Result<Vec<Mutation>> {
    let erb = path.ends_with(".erb");
    let compiled = erb
        .then(|| compile_erb(source))
        .transpose()
        .with_context(|| path.to_owned())?;
    let code = compiled.as_ref().map_or(source, |c| c.0.as_str());
    let opts = Options::default()
        .version(version)
        .partial_script(erb)
        .build();
    let result = ruby_prism::parse_with_options(code.as_bytes(), &opts);
    if let Some(err) = result.errors().next() {
        anyhow::bail!(
            "{path}:{}: {}",
            err.location().start_line(),
            String::from_utf8_lossy(err.message())
        );
    }
    let mut catalog = Catalog {
        code,
        path,
        rails,
        context: rails::Context::default(),
        parents: vec![],
        collect_entries: collect_entries && !erb,
        history: vec![],
        entry: None,
        counted: HashSet::new(),
        guarded: false,
        edits: vec![],
        leading_calls: vec![],
        guards: vec![],
        bindings: Default::default(),
        keyword_values: HashSet::new(),
    };
    catalog.visit(&result.node());
    let mut edits = catalog.edits;
    if code.contains("<<") {
        let mut heredocs = Heredocs::default();
        heredocs.visit(&result.node());
        if !heredocs.pairs.is_empty() {
            edits.retain_mut(|m| m.probe_span.is_some() || heredocs.adjust(code, m));
        }
    }
    // Preserve later source locations even in tests that skip the value.
    // After heredoc adjustment only exact Prism spans remain eligible.
    if !erb && !catalog.keyword_values.is_empty() {
        for m in &mut edits {
            if matches!(m.operator.as_str(), "ObjectLiteral" | "CallExpression")
                && catalog.keyword_values.contains(&(m.start, m.end))
            {
                let mut replacement = format!("({}", m.replacement);
                append_line_endings(&mut replacement, &source[m.start..m.end]);
                replacement.push(')');
                m.replacement = replacement;
                // Removing a binding can change later reads even if the
                // expression never executes. Keep the full selection then.
                if catalog.bindings.range(m.start..m.end).next().is_none() {
                    m.probe_span = Some(m.start..m.end);
                }
            }
        }
    }
    if let Some((_, regions)) = &compiled {
        edits.retain_mut(|m| {
            let Some((start, end)) = template_span(regions, m.start, m.end) else {
                return false;
            };
            m.start = start;
            m.end = end;
            m.static_site = false;
            true
        });
    }
    // Give the specific Rails rule control if removing the enclosing body
    // produces exactly the same edit as removing a single Rails declaration.
    edits.sort_by_key(|m| (m.start, m.end, !m.operator.starts_with("Rails")));
    let mut seen = HashSet::new();
    edits.retain(|m| seen.insert(output_key(source.as_bytes(), m)));
    for comment in result.comments() {
        let loc = comment.location();
        let Some(rest) = text(&loc).strip_prefix('#').map(str::trim_start) else {
            continue;
        };
        let Some(rest) = rest
            .strip_prefix("Stryker ")
            .or_else(|| rest.strip_prefix("RMT "))
        else {
            continue;
        };
        let (spec, reason) = rest
            .split_once(':')
            .unwrap_or((rest, "disabled by directive"));
        let Some((action, spec)) = spec.split_once(' ') else {
            continue;
        };
        if !matches!(action, "disable" | "restore" | "enable") {
            continue;
        }
        let (next, names) = spec
            .strip_prefix("next-line ")
            .map_or((false, spec), |s| (true, s));
        let offset = loc.start() as usize;
        let offset = if let Some((_, regions)) = &compiled {
            let Some(&(a, b, _)) = regions
                .iter()
                .find(|&&(a, _, n)| offset >= a && offset < a + n)
            else {
                continue;
            };
            b + (offset - a)
        } else {
            offset
        };
        let Some(line) = source[offset..].find('\n').map(|i| offset + i + 1) else {
            continue;
        };
        let end = if next {
            source[line..].find('\n').map_or(source.len(), |n| line + n)
        } else {
            source.len()
        };
        for m in edits
            .iter_mut()
            .filter(|m| m.start >= line && m.start < end)
        {
            if names
                .split(',')
                .any(|name| matches!(name.trim(), "all" | "*") || name.trim() == m.operator)
            {
                m.ignored = (action == "disable").then(|| reason.trim().to_string());
            }
        }
    }
    if !catalog.history.is_empty() {
        let history: Arc<[Entry]> = catalog.history.into();
        for edit in edits.iter_mut().filter(|m| m.entry.is_some()) {
            edit.history = Some(Arc::clone(&history));
        }
    }
    select(&mut edits)?;
    if !catalog.leading_calls.is_empty() || !catalog.guards.is_empty() {
        let mut active: HashSet<_> = edits
            .iter()
            .filter(|m| {
                m.ignored.is_none()
                    && (m.replacement == "nil"
                        || (m.operator == "ConditionalExpression" && m.replacement == "false"))
            })
            .map(|m| (m.start, m.end, m.replacement.as_str()))
            .collect();
        let source_span = |start, end| match &compiled {
            Some((_, regions)) => template_span(regions, start, end),
            None => Some((start, end)),
        };
        let redundant: HashSet<_> = catalog
            .leading_calls
            .into_iter()
            .filter_map(|(start, end, len, replacement)| {
                let skipped = start + len..end;
                if catalog.bindings.range(skipped.clone()).next().is_some()
                    || code[skipped].contains('\n')
                {
                    return None;
                }
                let span = source_span(start, end)?;
                if !active.contains(&(span.0, span.1, replacement)) {
                    return None;
                }
                // Prism visits outer calls first. Carry equivalence through
                // filtered intermediate links in a safe-navigation chain.
                active.insert((span.0, span.0 + len, "nil"));
                Some((span.0, span.0 + len))
            })
            .collect();
        let guards: HashSet<_> = catalog
            .guards
            .into_iter()
            .filter_map(|(start, end, predicate, off)| {
                let (a, b) = source_span(start, end)?;
                active.contains(&(a, b, "nil")).then_some((
                    a + (predicate.start - start),
                    a + (predicate.end - start),
                    off,
                ))
            })
            .collect();
        edits.retain(|m| {
            m.ignored.is_some()
                || match m.operator.as_str() {
                    "CallExpression" if m.replacement == "nil" => {
                        !redundant.contains(&(m.start, m.end))
                    }
                    "ConditionalExpression" => {
                        !guards.contains(&(m.start, m.end, m.replacement.as_str()))
                    }
                    _ => true,
                }
        });
    }
    Ok(edits)
}

// Prism locates a heredoc expression on its opening line. Its body may be
// outside every enclosing expression, even the method's statements node.
#[derive(Default)]
struct Heredocs {
    // Opener -> end of terminator, terminator -> opener.
    pairs: std::collections::BTreeMap<usize, usize>,
}

fn heredoc_close<'pr>(node: &Node<'pr>) -> Option<Location<'pr>> {
    if !node.location().as_slice().starts_with(b"<<") {
        return None;
    }
    match node {
        Node::StringNode { .. } => node.as_string_node()?.closing_loc(),
        Node::InterpolatedStringNode { .. } => node.as_interpolated_string_node()?.closing_loc(),
        Node::XStringNode { .. } => Some(node.as_x_string_node()?.closing_loc()),
        Node::InterpolatedXStringNode { .. } => {
            Some(node.as_interpolated_x_string_node()?.closing_loc())
        }
        _ => None,
    }
}

impl<'pr> Visit<'pr> for Heredocs {
    fn visit_branch_node_enter(&mut self, node: Node<'pr>) {
        self.visit_leaf_node_enter(node);
    }

    fn visit_leaf_node_enter(&mut self, node: Node<'pr>) {
        if let Some(close) = heredoc_close(&node) {
            let start = node.location().start() as usize;
            let last = close.start() as usize;
            // Preserve the line ending that separates the next statement.
            self.pairs.insert(
                start,
                last + text(&close).trim_end_matches(['\r', '\n']).len(),
            );
            self.pairs.insert(last, start);
        }
    }
}

impl Heredocs {
    fn adjust(&self, code: &str, edit: &mut Mutation) -> bool {
        let original = &code[edit.start..edit.end];
        // A wrapper retains the whole expression. Removing a method call
        // can likewise retain a receiver that contains the opener.
        if edit.replacement.contains(original) {
            return true;
        }
        let start = if original.starts_with(&edit.replacement) {
            edit.start + edit.replacement.len()
        } else {
            edit.start
        };
        let end = self
            .pairs
            .range(start..edit.end)
            .map(|(_, &mate)| mate)
            .max()
            .unwrap_or(0);
        if end > edit.end {
            // Never extend across a sibling argument, closing delimiter or comment.
            if !code[edit.end..]
                .split('\n')
                .next()
                .unwrap()
                .trim()
                .is_empty()
            {
                return false;
            }
            edit.end = end;
        }
        // A neighboring or retained opener still owns this terminator.
        !self
            .pairs
            .range(start..edit.end)
            .any(|(_, &mate)| mate < start)
    }
}

// Trim the common suffix, then the common prefix, of source and edited source.
// Compare across the edit boundary so removing either ! in !!x gives one key.
// Keep the actual Prism span intact for instrumentation, reports and IDs.
fn output_key(source: &[u8], edit: &Mutation) -> (usize, usize, Vec<u8>) {
    let prefix = &source[..edit.start];
    let replacement = edit.replacement.as_bytes();
    let suffix = source[..edit.end]
        .iter()
        .rev()
        .zip(replacement.iter().rev().chain(prefix.iter().rev()))
        .take_while(|(a, b)| a == b)
        .count();
    let end = edit.end - suffix;
    let new_end = edit.start + replacement.len() - suffix;
    let start = edit.start.min(end).min(new_end);
    let changed = prefix[start..]
        .iter()
        .chain(replacement)
        .take(new_end - start);
    let common = source[start..end]
        .iter()
        .zip(changed.clone())
        .take_while(|(a, b)| a == b)
        .count();
    (start + common, end, changed.skip(common).copied().collect())
}

fn text<'a>(loc: &Location<'a>) -> &'a str {
    std::str::from_utf8(loc.as_slice()).expect("Prism offset inside UTF-8 source")
}

fn append_line_endings(replacement: &mut String, original: &str) {
    for line in original.split_inclusive('\n').filter(|s| s.ends_with('\n')) {
        replacement.push_str(if line.ends_with("\r\n") { "\r\n" } else { "\n" });
    }
}

fn dependency(node: &ruby_prism::CallNode) -> bool {
    node.receiver().is_none()
        && node.message_loc().is_some_and(|m| {
            matches!(
                text(&m),
                "require" | "require_relative" | "load" | "autoload"
            )
        })
}

struct Catalog<'a, 'pr> {
    code: &'a str,
    path: &'a str,
    rails: bool,
    context: rails::Context<'pr>,
    parents: Vec<Node<'pr>>,
    collect_entries: bool,
    history: Vec<Entry>,
    entry: Option<usize>,
    // Lines already used by any statement in this method or block.
    counted: HashSet<usize>,
    guarded: bool,
    edits: Vec<Mutation>,
    // Outer span, leading call length in compiled Ruby bytes and equivalent replacement.
    leading_calls: Vec<(usize, usize, usize, &'static str)>,
    // Body span, predicate span and value that skips the only statement.
    guards: Vec<(usize, usize, std::ops::Range<usize>, &'static str)>,
    bindings: std::collections::BTreeSet<usize>,
    keyword_values: HashSet<(usize, usize)>,
}

// MRI puts a statement's line counter on its first instruction. Find the line
// evaluated first, which can differ from the first line in the source. Return
// None for unlisted syntax so that its tests are never narrowed by a guess.
fn entry_line(code: &str, node: &Node) -> Option<usize> {
    let own = Some(node.location().start_line() as usize);
    match node {
        Node::ParenthesesNode { .. } => entry_line(code, &node.as_parentheses_node()?.body()?),
        Node::BeginNode { .. } => entry_line(code, &node.as_begin_node()?.statements()?.as_node()),
        Node::StatementsNode { .. } => {
            entry_line(code, &node.as_statements_node()?.body().iter().next()?)
        }
        Node::IfNode { .. } => {
            let node = node.as_if_node()?;
            predicate_line(code, &node.predicate(), node.statements())
        }
        Node::UnlessNode { .. } => {
            let node = node.as_unless_node()?;
            predicate_line(code, &node.predicate(), node.statements())
        }
        Node::CaseNode { .. } => condition(code, &node.as_case_node()?.predicate()?),
        Node::AndNode { .. } => condition(code, &node.as_and_node()?.left()),
        Node::OrNode { .. } => condition(code, &node.as_or_node()?.left()),
        Node::RescueModifierNode { .. } => {
            entry_line(code, &node.as_rescue_modifier_node()?.expression())
        }
        Node::LocalVariableWriteNode { .. } => {
            entry_line(code, &node.as_local_variable_write_node()?.value())
        }
        Node::InstanceVariableWriteNode { .. } => {
            entry_line(code, &node.as_instance_variable_write_node()?.value())
        }
        Node::ReturnNode { .. } => match node.as_return_node()?.arguments() {
            Some(arguments) => entry_line(code, &arguments.arguments().iter().next()?),
            None => own,
        },
        Node::ArrayNode { .. } => match node.as_array_node()?.elements().iter().next() {
            Some(first) if !literal(&first) => entry_line(code, &first),
            _ => own,
        },
        Node::HashNode { .. } => match node.as_hash_node()?.elements().iter().next() {
            Some(pair) => {
                let pair = pair.as_assoc_node()?;
                if !literal(&pair.key()) {
                    None
                } else if literal(&pair.value()) {
                    own
                } else {
                    entry_line(code, &pair.value())
                }
            }
            None => own,
        },
        Node::CallNode { .. } => match node.as_call_node()?.receiver() {
            Some(receiver) => entry_line(code, &receiver),
            None => own,
        },
        Node::LocalVariableReadNode { .. }
        | Node::InstanceVariableReadNode { .. }
        | Node::InstanceVariableOrWriteNode { .. }
        | Node::ConstantReadNode { .. }
        | Node::ConstantPathNode { .. }
        | Node::SelfNode { .. } => own,
        _ => None,
    }
}

// Ruby may remove a literal condition together with its line counter.
fn condition(code: &str, node: &Node) -> Option<usize> {
    if let Some(group) = node.as_parentheses_node() {
        return condition(code, &group.body()?);
    }
    if let Some(group) = node.as_statements_node() {
        return condition(code, &group.body().iter().next()?);
    }
    let removable = literal(node) || matches!(node, Node::ArrayNode { .. } | Node::HashNode { .. });
    (!removable).then(|| entry_line(code, node))?
}

// A trailing condition runs before the code it guards but shares counters on
// the same line. Accept it only after that code's closing delimiters.
fn predicate_line(
    code: &str,
    predicate: &Node,
    body: Option<ruby_prism::StatementsNode>,
) -> Option<usize> {
    let line = condition(code, predicate)?;
    if let Some(body) = body.map(|body| body.location())
        && body.start() < predicate.location().start()
    {
        let end = body.end() as usize;
        let start = code[..end].rfind('\n').map_or(0, |newline| newline + 1);
        let closers = code[start..end].trim();
        if line != predicate.location().start_line() as usize
            || start <= body.start() as usize
            || !(closers == "end" || closers.bytes().all(|c| b")]}".contains(&c)))
        {
            return None;
        }
    }
    Some(line)
}

fn literal(node: &Node) -> bool {
    matches!(
        node,
        Node::NilNode { .. }
            | Node::TrueNode { .. }
            | Node::FalseNode { .. }
            | Node::IntegerNode { .. }
            | Node::FloatNode { .. }
            | Node::StringNode { .. }
            | Node::SymbolNode { .. }
    )
}

impl<'pr> Visit<'pr> for Catalog<'_, 'pr> {
    fn visit_statements_node(&mut self, node: &ruby_prism::StatementsNode<'pr>) {
        if !self.collect_entries {
            return ruby_prism::visit_statements_node(self, node);
        }
        let outer = self.entry;
        // Ruby gives code before a trailing condition no counter of its own.
        // A lambda can still put an unrelated counter on that line.
        let guarded = self.guarded;
        self.guarded |= self.parents.last().is_some_and(|parent| {
            let predicate = if let Some(parent) = parent.as_if_node() {
                parent.predicate()
            } else if let Some(parent) = parent.as_unless_node() {
                parent.predicate()
            } else if let Some(parent) = parent.as_while_node() {
                parent.predicate()
            } else if let Some(parent) = parent.as_until_node() {
                parent.predicate()
            } else {
                return false;
            };
            node.location().start() < predicate.location().start()
        });
        for statement in node.body().iter() {
            // Statements sharing a line also share its counter, which only
            // the first one compiled fires. Another branch can own it.
            if !self.guarded
                && let Some(line) = entry_line(self.code, &statement)
                && (self.counted.insert(line)
                    || std::iter::successors(self.entry, |&i| self.history[i].previous)
                        .any(|i| self.history[i].line == line))
            {
                self.history.push(Entry {
                    line,
                    previous: self.entry,
                });
                self.entry = Some(self.history.len() - 1);
            }
            let own = self.entry;
            self.visit(&statement);
            self.entry = own;
            // Reserve every line for later branches. An operand can carry the
            // counter when the statement itself has none.
            let span = statement.location();
            self.counted
                .extend(span.start_line() as usize..=span.end_line() as usize);
        }
        self.entry = outer;
        self.guarded = guarded;
    }
    // These bodies run separately from the statement that creates them.
    fn visit_def_node(&mut self, node: &ruby_prism::DefNode<'pr>) {
        self.separate(|visitor| ruby_prism::visit_def_node(visitor, node));
    }
    fn visit_lambda_node(&mut self, node: &ruby_prism::LambdaNode<'pr>) {
        self.separate(|visitor| ruby_prism::visit_lambda_node(visitor, node));
    }
    fn visit_block_node(&mut self, node: &ruby_prism::BlockNode<'pr>) {
        self.separate(|visitor| ruby_prism::visit_block_node(visitor, node));
    }
    fn visit_call_node(&mut self, node: &ruby_prism::CallNode<'pr>) {
        // Module paths are dependency declarations, not string data.
        if dependency(node) {
            // The skipped arguments may still bind locals or implicit parameters.
            if !self.leading_calls.is_empty() || !self.keyword_values.is_empty() {
                self.bindings.insert(node.location().start() as usize);
            }
            return;
        }
        ruby_prism::visit_call_node(self, node);
    }
    // Prism dispatches typed children directly, bypassing branch-enter hooks.
    fn visit_rescue_node(&mut self, node: &ruby_prism::RescueNode<'pr>) {
        if let Some(body) = node.statements() {
            self.edit(body.location(), "raise", "Rescue");
        }
        ruby_prism::visit_rescue_node(self, node);
    }
    fn visit_ensure_node(&mut self, node: &ruby_prism::EnsureNode<'pr>) {
        if let Some(body) = node.statements() {
            self.edit(body.location(), "nil", "Ensure");
        }
        ruby_prism::visit_ensure_node(self, node);
    }
    fn visit_branch_node_enter(&mut self, node: Node<'pr>) {
        if self.rails {
            self.context.enter(&node, self.path);
        }
        // Edits to a whole body are generated before entering its scope.
        let outer = matches!(
            node,
            Node::DefNode { .. } | Node::LambdaNode { .. } | Node::BlockNode { .. }
        )
        .then(|| self.entry.take());
        self.rules(&node);
        if let Some(outer) = outer {
            self.entry = outer;
        }
        self.parents.push(node);
    }
    fn visit_branch_node_leave(&mut self) {
        if let Some(node) = self.parents.pop()
            && self.rails
            && matches!(node, Node::ClassNode { .. } | Node::ModuleNode { .. })
        {
            self.context.leave();
        }
    }
    fn visit_leaf_node_enter(&mut self, node: Node<'pr>) {
        self.rules(&node);
    }
}

impl Catalog<'_, '_> {
    fn separate(&mut self, visit: impl FnOnce(&mut Self)) {
        let entry = self.entry.take();
        let counted = std::mem::take(&mut self.counted);
        let guarded = std::mem::take(&mut self.guarded);
        visit(self);
        (self.entry, self.counted, self.guarded) = (entry, counted, guarded);
    }
    fn edit(&mut self, loc: Location, replacement: &str, operator: &str) {
        self.replace(
            loc.start() as usize,
            loc.end() as usize,
            replacement,
            operator,
        );
    }
    fn replace(&mut self, start: usize, end: usize, replacement: &str, operator: &str) {
        if start >= end || self.code.get(start..end).is_none_or(|s| s == replacement) {
            return;
        }
        let static_site = !self
            .parents
            .iter()
            .any(|p| matches!(p, Node::DefNode { .. } | Node::LambdaNode { .. }));
        // Only use the entry of an array that is itself a statement. In a
        // nested array the line hit can belong solely to a deferred lambda.
        let array_entry = self
            .parents
            .rsplit(|n| {
                matches!(
                    n,
                    Node::StatementsNode { .. }
                        | Node::LambdaNode { .. }
                        | Node::BlockNode { .. }
                        | Node::DefNode { .. }
                )
            })
            .next()
            .and_then(|nodes| nodes.first())
            .and_then(|n| n.as_array_node())
            .and_then(|a| a.elements().iter().next())
            .and_then(|n| n.as_call_node().filter(|call| call.block().is_none()))
            .map(|first| first.location())
            .filter(|loc| loc.start_line() == loc.end_line())
            .map(|loc| loc.start_line() as usize);
        let default_definition_line = self.parents.iter().rev().find_map(|node| {
            let loc = if let Some(def) = node.as_def_node() {
                def.parameters()?.location()
            } else {
                node.as_lambda_node()?.parameters()?.location()
            };
            (loc.start() as usize <= start && end <= loc.end() as usize)
                .then(|| node.location().start_line() as usize)
        });
        self.edits.push(Mutation {
            start,
            end,
            replacement: replacement.into(),
            operator: operator.into(),
            ignored: None,
            static_site,
            probe_span: None,
            array_entry,
            entry: self.entry,
            history: None,
            default_definition_line,
            inline_branch: self.parents.iter().rev().any(|node| {
                let loc = node.location();
                matches!(
                    node,
                    Node::IfNode { .. }
                        | Node::UnlessNode { .. }
                        | Node::AndNode { .. }
                        | Node::OrNode { .. }
                ) && loc.start_line() == loc.end_line()
            }),
        });
    }
}
#[cfg(test)]
mod tests;
