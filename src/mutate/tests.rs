use super::*;

fn assert_edit(src: &str, path: &str, id: &str, original: &str, expected: &str) {
    let edits = generate(path, src, true).unwrap();
    let m = edits
        .iter()
        .find(|m| m.operator == id && &src[m.start..m.end] == original && m.replacement == expected)
        .unwrap_or_else(|| panic!("missing {id} {original} -> {expected} in {src}: {edits:?}"));
    let mut changed = src.to_string();
    changed.replace_range(m.start..m.end, &m.replacement);
    assert!(
        ruby_prism::parse(changed.as_bytes()).is_success(),
        "{changed}"
    );
}

#[test]
fn lambda_body_preserves_enclosing_default_probe() {
    let edits = generate("callback.rb", "def f(cb = -> { false }) = cb.call", false).unwrap();
    for operator in ["ArrowFunction", "BooleanLiteral"] {
        let edit = edits.iter().find(|m| m.operator == operator).unwrap();
        assert_eq!(edit.default_definition_line, Some(1), "{edit:?}");
    }
}

#[test]
fn lambda_defaults_do_not_inherit_outer_array_contexts() {
    let source = "def prices(v)\n  [\n    v + 1,\n    ->(x = Array([1,\n      v + 2,\n      3])) { x }\n  ]\nend";
    let offset = source.find("+ 2").unwrap();
    let edits = generate("price.rb", source, false).unwrap();
    let addition = edits
        .iter()
        .find(|m| m.start == offset && m.replacement == "-")
        .unwrap();
    assert_eq!(addition.array_entry, None);
}

fn entry_edits(source: &str) -> Vec<Mutation> {
    generate_for_coverage("entry.rb", source, false, Version::CRuby4_0, true, |_| {
        Ok(())
    })
    .unwrap()
}

#[test]
fn entry_lines_are_opt_in_and_shared_across_statements() {
    let source = "def run(v)\n  first(v + 1)\n  second(v + 2)\nend\n";
    let default = generate("entry.rb", source, false).unwrap();
    assert!(
        default
            .iter()
            .all(|m| m.history.is_none() && m.entry.is_none())
    );
    let edits = entry_edits(source);
    let addition = |s: &str| {
        edits
            .iter()
            .find(|m| m.start == source.find(s).unwrap() && m.replacement == "-")
            .unwrap()
    };
    let first = addition("+ 1");
    let second = addition("+ 2");
    assert!(Arc::ptr_eq(
        first.history.as_ref().unwrap(),
        second.history.as_ref().unwrap()
    ));
    assert!(first.entry_lines().eq([2]));
    assert!(second.entry_lines().eq([3, 2]));
}

#[test]
fn entry_lines_always_run_before_the_edit() {
    let mut cases = vec![];
    // Every body evaluates `site + 9`. None calls the lambdas or `idle` blocks.
    for (body, counted) in [
        ("own ||\n  site + 9", true),
        ("x = [\n  own,\n  site + 9\n]", true),
        ("{\n  a: own,\n  b: site + 9\n}", true),
        ("[-> { 2 },\n  site + 9]", false),
        ("[own,\n  site + 9].first", true),
        ("nil || -> { 2 } &&\n  site + 9", false),
        ("idle { 2 }\n  .then(\n    site + 9\n  )", true),
        ("own\n[\n  1,\n  site + 9\n]", true),
        ("echo(-> { 2 },\n  own,\n  site + 9\n) if own.nil?", true),
        ("echo(-> { 2 }, own,\n  site + 9) unless own", false),
        (
            "begin\n  echo(1,\n    site + 9)\nend while -> { 2 }.nil?",
            false,
        ),
        (
            "begin\n  raise\nrescue StandardError\n  echo(1,\n    site + 9)\nend",
            true,
        ),
        ("[1].each do\n  echo(1,\n    site + 9)\nend", true),
        ("own\n[\n  -> { 2 },\n  site + 9\n]", true),
        ("[\n  -> { 2 },\n  site + 9\n]", false),
        ("own ? [\n  -> { 2 },\n  site + 9\n] : 1", true),
        ("own ? 1 : echo(-> { 2 },\n  site + 9)", true),
        ("echo(-> { 2 },\n  site + 9) while own.nil?", false),
        ("(echo(-> { 2 },\n  site + 9\n) if own.nil?)", true),
        ("x = (echo(-> { 2 },\n  site + 9\n) unless own)", true),
        ("own.nil? && echo(idle { 2 },\n  site + 9)", true),
        (
            "x = begin\n  own\n  { a: -> { 2 },\n    b: site + 9 }\nend",
            true,
        ),
        ("return [-> { 2 },\n  site + 9]", false),
        ("[(site + 9), -> { 2 }]\n  .first unless echo(\n  1)", false),
        ("own ? -> { 2 } : echo(1,\n  site + 9)", true),
        ("own.nil? ? (own ?\n  1 : (site + 9)) : 2", true),
        ("\"#{echo(-> { 2 },\n  site + 9)}\"", true),
        (
            "case own\nwhen nil then echo(-> { 2 },\n  site + 9)\nend",
            true,
        ),
        ("echo(-> { 2 },\n  site + 9) rescue 1", true),
        (
            "begin\n  own\nensure\n  echo(-> { 2 },\n    site + 9)\nend",
            true,
        ),
        ("@x ||= echo(-> { 2 },\n  site + 9)", true),
        ("a, b = -> { 2 },\n  site + 9", false),
        ("echo(*[-> { 2 }],\n  **{ a: site + 9 })", true),
        (
            "if own\n  1\nelsif idle { 2 } ||\n    site + 9\n  3\nend",
            true,
        ),
    ] {
        let source = format!("def run\n{body}\nend\n");
        let edits = entry_edits(&source);
        let start = source.find("+ 9").unwrap();
        let edit = edits
            .iter()
            .find(|m| m.start == start && m.replacement == "-")
            .unwrap_or_else(|| panic!("missing edit in {body}"));
        cases.push(serde_json::json!([
            source,
            edit.entry_lines().collect::<Vec<_>>(),
            counted
        ]));
    }
    let output = std::process::Command::new("ruby")
        .args([
            "-W0",
            "-rcoverage",
            "-rjson",
            "-rtempfile",
            "-e",
            r##"
def own = nil
def idle = self
def echo(*) = nil
def site = (throw :site, Coverage.peek_result[$path][:lines])
JSON.parse(ARGV[0]).each do |source, lines, counted|
  Tempfile.create(["entry", ".rb"]) do |file|
    file.write(source)
    file.close
    $path = file.path
    Coverage.start(lines: true)
    load $path
    before = Coverage.peek_result[$path][:lines]
    after = catch(:site) { run; nil }
    # Some samples only check that a skipped expression adds no false entry.
    after ||= Coverage.peek_result[$path][:lines]
    numeric = lines.select { |line| after[line - 1] }
    missed = numeric.reject { |line| after[line - 1] > before[line - 1] }
    abort "#{lines} missed #{missed} in\n#{source}#{after}" if missed.any?
    abort "#{lines} has no counter in\n#{source}#{after}" if counted && numeric.empty?
    Coverage.result
  end
end
"##,
        ])
        .arg(serde_json::Value::from(cases).to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn entry_lines_stop_at_deferred_bodies() {
    for source in [
        "def f\n  own\n  -> { [\n    1,\n    v + 2\n  ] }\nend",
        "def f(cb = [\n  1,\n  v + 2\n])\n  cb\nend",
        "def f\n  own\n  each { |x = [\n    1,\n    v + 2]| x }\nend",
    ] {
        let edits = entry_edits(source);
        let start = source.find("+ 2").unwrap();
        let edit = edits
            .iter()
            .find(|m| m.start == start && m.replacement == "-")
            .unwrap();
        let own = 1 + source[..source.find("own").unwrap_or(0)]
            .matches('\n')
            .count();
        assert!(
            !source.contains("own") || !edit.entry_lines().any(|line| line == own),
            "{source}: {:?}",
            edit.entry_lines().collect::<Vec<_>>()
        );
    }
}

#[test]
fn heredoc_probes_require_a_single_plain_literal() {
    for (body, expected) in [
        ("<<TEXT\nabc\nTEXT", 1),
        ("<<TEXT\n#{value}\nTEXT", 0),
        ("<<TEXT if value\nabc\nTEXT", 0),
        ("a = <<A; b = <<B\nabc\nA\ndef\nB", 0),
        ("<<TEXT\nabc\nTEXT\n__LINE__", 1),
        ("<<TEXT\nabc\nTEXT\n  .strip", 0),
    ] {
        let source = format!("def text(value)\n{body}\nend\n");
        let edits = generate("text.rb", &source, false).unwrap();
        let strings: Vec<_> = edits
            .iter()
            .filter(|m| m.operator == "StringLiteral")
            .enumerate()
            .collect();
        assert!(!strings.is_empty(), "{body}");
        let mut probes = vec![];
        if let Some((code, placed)) = instrument_with_probes(&source, &strings, &mut probes) {
            assert_eq!(code, source);
            assert!(placed.is_empty());
        }
        assert_eq!(probes.len(), expected, "{body}");
    }
}

#[test]
fn clearing_a_heredoc_preserves_locations_for_non_visiting_tests() -> Result<()> {
    for (opener, newline) in [("<<~TEXT", "\n"), ("<<'TEXT'", "\r\n")] {
        let src = format!("def label\n  {opener}\n  abc\n  def\nTEXT\nend\ndef later\n  caller_locations(0, 1).first.lineno\nend\n").replace('\n', newline);
        let edit = generate("x.rb", &src, false)?
            .into_iter()
            .find(|m| m.operator == "StringLiteral")
            .unwrap();
        let mut changed = src.clone();
        changed.replace_range(edit.start..edit.end, &edit.replacement);
        changed.push_str("raise unless method(:later).source_location[1] == 7 && later == 8\nraise unless label == ''\n");
        assert!(
            std::process::Command::new("ruby")
                .args(["-e", &changed])
                .status()?
                .success(),
            "{changed}"
        );
    }
    Ok(())
}

#[test]
fn heredocs_keep_openers_and_bodies_together() {
    for body in [
        "<<~SQL.strip\n  SELECT 1 FROM widgets\nSQL",
        "<<~SQL.strip\r\n  SELECT #{id}\r\nSQL",
        "fetch(<<A, <<B)\nfirst arg\nA\nsecond arg\nB",
        "require <<'LIB'\nmy_library\nLIB",
        "<<`CMD`\necho hello\nCMD",
        "<<`CMD`\necho #{name}\nCMD",
    ] {
        let src = format!("def query\n{body}\nend\n");
        assert_edit(&src, "query.rb", "MethodBody", body, "nil");
    }
    let call = "fetch(<<~SQL)\n  SELECT 1\nSQL";
    assert_edit(
        &format!("def query\nv = {call}\nv\nend"),
        "query.rb",
        "CallExpression",
        call,
        "nil",
    );
    let src = "def query\n<<~SQL.strip\n  SELECT 1\nSQL\nend";
    assert_edit(
        src,
        "query.rb",
        "MethodExpression",
        "<<~SQL.strip",
        "<<~SQL",
    );
    assert_edit(src, "query.rb", "StringLiteral", "  SELECT 1\nSQL", "SQL\n");
    for body in [
        "fetch(<<A.strip, keep)\nfirst arg\nA",
        "fetch(<<A, <<B.strip)\nfirst arg\nA\nsecond arg\nB",
        "fetch(<<A, other(\nfirst arg\nA\n  2))",
        "first(<<A); second(<<B)\nfirst arg\nA\nsecond arg\nB",
        "\"value #{<<~SQL.strip} after\"\n SELECT 1\nSQL",
        "<<~SQL\n SELECT 1\nSQL\n .strip",
        "<<~SQL.strip(<<~OTHER)\n select\nSQL\n extra\nOTHER",
    ] {
        let src = format!("def query\n{body}\nend\n");
        let edits = generate("query.rb", &src, false).unwrap();
        assert!(edits.iter().any(|m| m.operator == "MethodBody"));
        for m in edits {
            let mut changed = src.clone();
            changed.replace_range(m.start..m.end, &m.replacement);
            assert!(
                ruby_prism::parse(changed.as_bytes()).is_success(),
                "{m:?}\n{changed}"
            );
        }
    }
}

#[test]
fn exact_spans_and_grammar() {
    for (src, id, before, after) in [
        ("def adult?(age) = age >= 18", "EqualityOperator", ">=", ">"),
        ("ö = a + b", "ArithmeticOperator", "+", "-"),
        ("flags << 3", "BitwiseOperator", "<<", ">>"),
        ("x += 1", "UpdateOperator", "+=", "-="),
        ("o[i()] *= 7", "AssignmentOperator", "*=", "/="),
        ("@x ||= y", "AssignmentOperator", "||=", "&&="),
        ("a && b", "LogicalOperator", "&&", "||"),
        ("if a; b; end", "ConditionalExpression", "a", "false"),
        ("x unless ready?", "ConditionalExpression", "ready?", "true"),
        ("x ? y : z", "ConditionalExpression", "x", "true"),
        ("while x; y; end", "ConditionalExpression", "x", "false"),
        ("(1..4)", "Range", "..", "..."),
        ("(0.0..1.0).cover?(rate)", "NumericLiteral", "0.0", "1.0"),
        ("(0.0..1.0).cover?(rate)", "NumericLiteral", "1.0", "0.0"),
        ("0.00", "NumericLiteral", "0.00", "1.0"),
        ("0e0", "NumericLiteral", "0e0", "1.0"),
        ("-0.0", "NumericLiteral", "-0.0", "1.0"),
        ("+1_0.0e-2", "NumericLiteral", "+1_0.0e-2", "0.0"),
        ("-2.5", "UnaryOperator", "-", "+"),
        ("0", "NumericLiteral", "0", "1"),
        ("0x0", "NumericLiteral", "0x0", "1"),
        ("4294967296", "NumericLiteral", "4294967296", "0"),
        ("!foo", "UnaryOperator", "!", ""),
        ("['hi']", "ArrayDeclaration", "['hi']", "[]"),
        ("f({a: 1})", "ObjectLiteral", "{a: 1}", "{}"),
        ("false", "BooleanLiteral", "false", "true"),
        ("'hello'", "StringLiteral", "'hello'", "\"\""),
        (
            "x = \"hi #{who}\"",
            "StringLiteral",
            "\"hi #{who}\"",
            "\"\"",
        ),
        ("s = <<~TXT\nhi\nTXT\n", "StringLiteral", "hi\n", ""),
        (":hello", "SymbolLiteral", ":hello", ":__rmt_mutated__"),
        ("->(x) { x + 1 }", "ArrowFunction", "x + 1", "nil"),
        ("xs.map { |x| x + 1 }", "BlockStatement", "x + 1", "nil"),
        ("def f(x=1,y: 2); x; end", "DefaultArgument", "1", "nil"),
        ("def f(x=1,y: 2); x; end", "KeywordDefault", "2", "nil"),
        ("def f; return x; end", "MethodBody", "return x", "nil"),
        ("def f; yield; x; end", "Delegation", "yield", "nil"),
        ("def f; return x; y; end", "ControlFlow", "return x", "nil"),
        (
            "begin; foo; rescue; bar; ensure; baz; end",
            "Rescue",
            "bar",
            "raise",
        ),
        (
            "begin; foo; rescue; bar; ensure; baz; end",
            "Ensure",
            "baz",
            "nil",
        ),
        ("xs.all?(&:odd?)", "MethodExpression", "all?", "any?"),
        ("x = foo()", "CallExpression", "foo()", "nil"),
        ("x&.value", "OptionalChaining", "&.", "."),
        ("x.nil?", "NilGuard", "x.nil?", "!(x.nil?)"),
        (r"/\A[a-z]+\d?$/i", "Regex", "[", "[^"),
        (r"/\A[a-z]+\d?$/i", "Regex", "d", "D"),
        (r"/\A[a-z]+\d?$/i", "Regex", "i", ""),
        (r"/#{prefix}\d+/", "Regex", "+", "*"),
    ] {
        assert_edit(src, "file.rb", id, before, after)
    }
}

#[test]
fn output_keys_match_byte_for_byte_source_equality() {
    use std::collections::HashMap;
    let mut edit = generate("x.rb", "true", false).unwrap().pop().unwrap();
    for source in ["!¡!!!", "abababa", "éééx"] {
        let mut keys = HashMap::new();
        let mut outputs = HashMap::new();
        for (start, _) in source.char_indices() {
            for end in start + 1..=source.len() {
                if !source.is_char_boundary(end) {
                    continue;
                }
                for replacement in ["", "!", "é", "éé", "ab", "bab", "ababa"] {
                    edit.start = start;
                    edit.end = end;
                    edit.replacement = replacement.into();
                    let key = output_key(source.as_bytes(), &edit);
                    let mut output = source.to_owned();
                    output.replace_range(start..end, replacement);
                    assert_eq!(keys.entry(output.clone()).or_insert(key.clone()), &key);
                    assert_eq!(outputs.entry(key).or_insert(output.clone()), &output);
                }
            }
        }
    }
}

#[test]
fn nil_and_false_coalesce_only_for_complete_truth_tests() {
    let call = "request.ready?";
    for source in [
        "return :yes if request.ready?",
        "submit unless request.ready?",
        "while request.ready?; run; end",
        "request.ready? ? submit : wait",
    ] {
        let edits = generate("x.rb", source, false).unwrap();
        let at_call = |m: &&Mutation| &source[m.start..m.end] == call;
        let mut matches = edits.iter().filter(at_call);
        assert!(!matches.clone().any(|m| m.replacement == "nil"), "{source}");
        assert!(
            matches.any(|m| m.operator == "ConditionalExpression" && m.replacement == "false"),
            "{source}"
        );
    }
    for source in [
        "value = request.ready?",
        "if value = request.ready?; run; end",
        "run if request.ready? || notify()",
        "run if check(request.ready?)",
        "until request.ready?; run; end",
        "ready ? request.ready? : wait",
        "if enabled; request.ready?; end",
    ] {
        assert_edit(source, "x.rb", "CallExpression", call, "nil");
    }
}

#[test]
fn only_the_left_call_of_a_complete_and_predicate_matches_false() {
    let condition = "record.ready? && record.active?";
    for source in [
        "return :yes if record.ready? && record.active?",
        "submit unless record.ready? && record.active?",
        "while record.ready? && record.active?; run; end",
        "record.ready? && record.active? ? submit : wait",
    ] {
        let edits = generate("x.rb", source, false).unwrap();
        let has_nil = |call: &str| {
            edits.iter().any(|m| {
                m.operator == "CallExpression"
                    && m.replacement == "nil"
                    && &source[m.start..m.end] == call
            })
        };
        assert!(!has_nil("record.ready?"), "{source}");
        assert!(has_nil("record.active?"), "{source}");
        assert_edit(source, "x.rb", "ConditionalExpression", condition, "false");
    }
    let erb = "é <% if record.ready? && record.active? %>yes<% end %>";
    let edits = generate("views/show.html.erb", erb, true).unwrap();
    assert!(
        edits
            .iter()
            .any(|m| m.replacement == "false" && &erb[m.start..m.end] == condition)
    );
    assert!(
        !edits
            .iter()
            .any(|m| m.replacement == "nil" && &erb[m.start..m.end] == "record.ready?")
    );

    for source in [
        "value = record.ready? && record.active?",
        "run if record.ready? || record.active?",
        "run if record.ready? && record.active? || fallback",
        "run if check(record.ready? && record.active?)",
        "run if record.ready?.valid? && record.active?",
        "run if ready && record.ready?",
        "until record.ready? && record.active?; run; end",
        "if record.ready? and record.active?; run; end",
        "run if record.ready? && (saved = record.active?)",
        "run if record.ready? && check(saved ||= record.active?)",
        "run if record.ready? && (saved, other = values)",
        "run if record.ready? && (value in [saved])",
        "-> { run if record.ready? && _1 }",
        "-> { run if record.ready? && it.active? }",
        "-> { run if record.ready? && require(_1) }",
        "run if record.ready? && require(path = 'x')",
        "run if record.ready? &&\n  record.active?\nputs __LINE__",
        "# RMT disable next-line ConditionalExpression\nrun if record.ready? && record.active?",
    ] {
        assert_edit(source, "x.rb", "CallExpression", "record.ready?", "nil");
    }
}

#[test]
fn and_chains_keep_one_active_edit_for_each_observable_result() -> Result<()> {
    let chain = "x.ready? && x.open? && x.safe?";
    for (body, replacement) in [
        (format!("return :yes if {chain}\n  :no"), "false"),
        (chain.to_string(), "nil"),
    ] {
        let src = format!("def check(x)\n  {body}\nend");
        let edits = generate("x.rb", &src, false)?;
        let has = |text: &str, value: &str| {
            edits
                .iter()
                .any(|m| &src[m.start..m.end] == text && m.replacement == value)
        };
        assert!(has(chain, replacement) && has(chain, "false"), "{edits:?}");
        assert!(!has("x.ready?", "nil"));
        assert!(has("x.open?", "nil") && has("x.safe?", "nil"));
        let filtered = generate_filtered("x.rb", &src, false, Version::CRuby4_0, |edits| {
            edits.retain(|m| &src[m.start..m.end] != chain || m.replacement != replacement);
            Ok(())
        })?;
        assert!(
            filtered
                .iter()
                .any(|m| &src[m.start..m.end] == "x.ready?" && m.replacement == "nil")
        );
    }
    for src in [
        "def f(x) = x.ready? || x.open? && x.safe?",
        "def f(x) = x.ready? && x.open? || x.safe?",
        "def f(x); log; x.ready? && x.safe?; end",
        "def f(x) = x.ready? && x.open? && (seen = x.safe?)",
        "-> { x.ready? && x.open? && _1 }",
        "-> { x.ready? && x.open? && it }",
        "run if x.ready? && x.open? && (seen = x.safe?)",
        "run if x.ready? && x.open? &&\n x.safe?\nputs __LINE__",
        "# RMT disable next-line MethodBody\ndef f(x) = x.ready? && x.open?",
    ] {
        assert_edit(src, "x.rb", "CallExpression", "x.ready?", "nil");
    }
    Ok(())
}

#[test]
fn sole_guards_skip_only_the_forced_off_edit_when_the_body_is_active() -> Result<()> {
    let mut script = String::from(
        "x = Object.new\ndef x.ready?; $calls << :ready; true; end\ndef x.update; $calls << :update; end\n",
    );
    for (src, body, off, call) in [
        (
            "def f(x); x.update if x.ready?; end",
            "MethodBody",
            "false",
            "f(x)",
        ),
        (
            "def f(x); [x].map { |v| v.update unless v.ready? }; end",
            "BlockStatement",
            "true",
            "f(x).first",
        ),
        (
            "def f(x); -> { x.update if x.ready? }.call; end",
            "ArrowFunction",
            "false",
            "f(x)",
        ),
    ] {
        let edits = generate("x.rb", src, false)?;
        let forced = |m: &&Mutation| m.operator == "ConditionalExpression" && m.replacement == off;
        assert!(!edits.iter().any(|m| forced(&m)), "{edits:?}");
        let remaining = generate_filtered("x.rb", src, false, Version::CRuby4_0, |edits| {
            edits.retain(|m| m.operator != body);
            Ok(())
        })?;
        let body_edit = edits.iter().find(|m| m.operator == body).unwrap();
        let off_edit = remaining.iter().find(forced).unwrap();
        let action = edits
            .iter()
            .find(|m| m.operator == "CallExpression" && src[m.start..m.end].ends_with(".update"))
            .unwrap();
        for (m, calls) in [(body_edit, "[]"), (off_edit, "[]"), (action, "[:ready]")] {
            let mut code = src.to_owned();
            code.replace_range(m.start..m.end, &m.replacement);
            script.push_str(&format!(
                "{code}\n$calls = []\nraise unless {call}.nil? && $calls == {calls}\n"
            ));
        }
    }
    assert!(
        std::process::Command::new("ruby")
            .args(["-e", &script])
            .status()?
            .success()
    );
    for src in [
        "def f(x); log; x.update if x.ready?; end",
        "def f(x); x.update if x.ready?; rescue; nil; end",
        "def f(x); x.update if x.ready?; ensure; log; end",
        "def f(x); if x.ready?; x.update; else; log; end; end",
        "def f(x); if x.ready?; log; x.update; end; end",
        "def f(x); y = x.update if x.ready?; end",
        "def f(x); return x.update if x.ready?; end",
        "def f(x); x.update if\n x.ready?; end",
        "-> { _1.update if x.ready? }",
        "-> { it.update if x.ready? }",
        "-> { x.update { log } if x.ready? }",
        "# RMT disable next-line MethodBody\ndef f(x); x.update if x.ready?; end",
    ] {
        assert_edit(src, "x.rb", "ConditionalExpression", "x.ready?", "false");
    }
    Ok(())
}

#[test]
fn no_keyword_hash_or_comment_edits() {
    let src = "f(key: 'a >= b') # 1 == 2";
    let edits = generate("x.rb", src, false).unwrap();
    assert!(edits.iter().all(|m| !matches!(
        m.operator.as_str(),
        "ObjectLiteral" | "EqualityOperator" | "SymbolLiteral"
    )));
    assert!(generate("x.rb", "def incomplete(", false).is_err());
}

#[test]
fn selective_directives() {
    let src = "# Stryker disable next-line EqualityOperator: equivalent\na == b\nx == y\n# RMT disable all\ntrue\n# RMT restore all\nfalse";
    let edits = generate("x.rb", src, false)
        .unwrap()
        .into_iter()
        .filter(|m| m.operator != "ConditionalExpression")
        .collect::<Vec<_>>();
    assert_eq!(
        edits
            .iter()
            .map(|m| m.ignored.as_deref())
            .collect::<Vec<_>>(),
        [
            Some("equivalent"),
            None,
            Some("disabled by directive"),
            None
        ]
    );
}

#[test]
fn rails_dsl_needs_evidence() {
    let mut covered = HashSet::new();
    let mut check = |base: &str, cases: &[(&'static str, &str, &str, &str)]| {
        for &(id, body, before, after) in cases {
            covered.insert(id);
            let (path, src, unrelated) = match base {
                "routes" => (
                    "config/routes.rb",
                    format!("Rails.application.routes.draw do\n{body}\nend"),
                    format!("router.draw do\n{body}\nend"),
                ),
                "duration" => (
                    "app/x.rb",
                    body.to_owned(),
                    body.replace("2.days", "calendar.days"),
                ),
                _ => (
                    "app/x.rb",
                    format!("class X < {base}\n{body}\nend"),
                    format!("class X < Other\n{body}\nend"),
                ),
            };
            assert_edit(&src, path, id, before, after);
            for (source, enabled) in [(&src, false), (&unrelated, true)] {
                assert!(
                    generate(path, source, enabled)
                        .unwrap()
                        .iter()
                        .all(|m| !m.operator.starts_with("Rails")),
                    "{id} in {source} with rails={enabled}"
                );
            }
        }
    };
    check(
        "ActiveRecord::Base",
        &[
            ("RailsWhere", "where(active: true)", "where", "where.not"),
            ("RailsWhereNot", "where.not(active: true)", ".not", ""),
            ("RailsOrder", "order(:age)", "order", "reorder"),
            ("RailsReorder", "reorder(:age)", "reorder", "order"),
            ("RailsOrderDirection", "order(age: :asc)", ":asc", ":desc"),
            ("RailsJoins", "joins(:user)", "joins", "left_joins"),
            ("RailsLeftJoins", "left_joins(:user)", "left_joins", "joins"),
            ("RailsRemoveLimit", "X.limit(1)", "X.limit(1)", "X"),
            ("RailsRemoveOffset", "offset(2)", "offset(2)", "all"),
            ("RailsRemoveDistinct", "distinct", "distinct", "all"),
            ("RailsRemoveLock", "lock", "lock", "all"),
            ("RailsRemoveIncludes", "includes(:x)", "includes(:x)", "all"),
            ("RailsRemoveGroup", "group(:age)", "group(:age)", "all"),
            ("RailsRemoveHaving", "having('x')", "having('x')", "all"),
            ("RailsFind", "find(1)", "find", "find_by_id"),
            ("RailsFindBy", "find_by(id: 1)", "find_by", "find_by!"),
            ("RailsFindByBang", "find_by!(id: 1)", "find_by!", "find_by"),
            ("RailsCreate", "create", "create", "create!"),
            ("RailsCreateBang", "create!", "create!", "create"),
            (
                "RailsTransaction",
                "transaction { work }",
                "transaction",
                "tap",
            ),
        ],
    );
    check(
        "ApplicationRecord",
        &[
            ("RailsSave", "def f = save", "save", "save!"),
            ("RailsSaveBang", "def f = save!", "save!", "save"),
            ("RailsUpdate", "def f = update(x)", "update", "update!"),
            ("RailsUpdateBang", "def f = update!(x)", "update!", "update"),
            ("RailsDestroy", "def f = destroy", "destroy", "delete"),
            (
                "RailsScope",
                "scope :x, -> { all }",
                "scope :x, -> { all }",
                "nil",
            ),
            (
                "RailsDefaultScope",
                "default_scope { all }",
                "default_scope { all }",
                "nil",
            ),
            ("RailsEnum", "enum :x, [:y]", "enum :x, [:y]", "nil"),
            ("RailsHasMany", "has_many :xs", "has_many :xs", "nil"),
            ("RailsHasOne", "has_one :x", "has_one :x", "nil"),
            ("RailsBelongsTo", "belongs_to :x", "belongs_to :x", "nil"),
            (
                "RailsAssociationOptional",
                "belongs_to :owner, optional: true",
                "true",
                "false",
            ),
            (
                "RailsDependent",
                "has_many :xs, dependent: :destroy",
                ":destroy",
                ":nullify",
            ),
            ("RailsValidate", "validate :x", "validate :x", "nil"),
            (
                "RailsValidates",
                "validates :age, presence: true",
                "validates :age, presence: true",
                "nil",
            ),
            (
                "RailsValidationOption",
                "validates :age, presence: true",
                "true",
                "false",
            ),
            ("RailsCallback", "before_save :x", "before_save :x", "nil"),
            ("RailsCondition", "before_save :x, if: :y", "if:", "unless:"),
            ("RailsBlank", "name.blank?", "blank?", "present?"),
            ("RailsPresent", "name.present?", "present?", "blank?"),
        ],
    );
    check(
        "ApplicationController",
        &[
            (
                "RailsBeforeAction",
                "before_action :authenticate",
                "before_action",
                "after_action",
            ),
            (
                "RailsAfterAction",
                "after_action :x",
                "after_action",
                "before_action",
            ),
            (
                "RailsAroundAction",
                "around_action :x",
                "around_action :x",
                "nil",
            ),
            (
                "RailsSkipBeforeAction",
                "skip_before_action :x",
                "skip_before_action :x",
                "nil",
            ),
            (
                "RailsFilterActions",
                "before_action :x, only: :y",
                "only:",
                "except:",
            ),
            (
                "RailsParameterRequired",
                "params.require(:user)",
                "require",
                "fetch",
            ),
            (
                "RailsPermittedParameters",
                "params.permit(:x)",
                "params.permit(:x)",
                "nil",
            ),
            ("RailsRedirect", "redirect_to x", "redirect_to x", "nil"),
            (
                "RailsHeadStatus",
                "head :ok",
                ":ok",
                ":internal_server_error",
            ),
            (
                "RailsResponseStatus",
                "def show(status:)\nrender json: { ok: true }, status:\nend",
                "status:",
                "status: :internal_server_error",
            ),
            (
                "RailsResponseStatus",
                "redirect_to x, status:",
                "status:",
                "status: :internal_server_error",
            ),
            (
                "RailsResponseStatus",
                "render status: :ok",
                ":ok",
                ":internal_server_error",
            ),
        ],
    );
    check(
        "ApplicationJob",
        &[
            ("RailsQueueAs", "queue_as :x", "queue_as :x", "nil"),
            (
                "RailsPerformNow",
                "X.perform_now",
                "perform_now",
                "perform_later",
            ),
            (
                "RailsPerformLater",
                "X.perform_later",
                "perform_later",
                "perform_now",
            ),
            (
                "RailsDiscard",
                "discard_on Error",
                "discard_on Error",
                "nil",
            ),
            (
                "RailsRetry",
                "retry_on StandardError",
                "retry_on StandardError",
                "nil",
            ),
            (
                "RailsRetryAttempts",
                "retry_on Error, attempts: 4",
                "4",
                "1",
            ),
            ("RailsRetryWait", "retry_on Error, wait: 4", "4", "0"),
        ],
    );
    check(
        "ApplicationMailer",
        &[
            ("RailsMail", "mail(to: user)", "mail(to: user)", "nil"),
            (
                "RailsDeliverLater",
                "mail(to: user).deliver_later",
                "deliver_later",
                "deliver_now",
            ),
            (
                "RailsDeliverNow",
                "X.welcome.deliver_now",
                "deliver_now",
                "deliver_later",
            ),
        ],
    );
    check(
        "routes",
        &[
            ("RailsGet", "get 'x'", "get", "post"),
            ("RailsPost", "post 'x'", "post", "get"),
            (
                "RailsConstraints",
                "constraints(x) { y }",
                "constraints(x) { y }",
                "nil",
            ),
            (
                "RailsRouteConstraints",
                "get 'x', constraints:",
                "constraints:",
                "constraints: {}",
            ),
            (
                "RailsRouteConstraints",
                "get 'x', constraints: {id: /x/}",
                "{id: /x/}",
                "{}",
            ),
        ],
    );
    check(
        "duration",
        &[
            ("RailsAgo", "2.days.ago", "ago", "from_now"),
            ("RailsFromNow", "2.days.from_now", "from_now", "ago"),
        ],
    );
    let documented = include_str!("../../docs/catalog.md")
        .lines()
        .filter(|line| line.starts_with('|'))
        .flat_map(|line| line.split([',', ' ']))
        .filter(|word| word.starts_with("Rails"))
        .collect::<HashSet<_>>();
    assert_eq!(covered, documented);
    let unrelated = "class A < ApplicationRecord; def self.where(x); x; end; where(a: 1); repo.where(a: 2); end";
    assert!(
        generate("app/x.rb", unrelated, true)
            .unwrap()
            .iter()
            .all(|m| m.operator != "RailsWhere")
    );
}

#[test]
fn switch_alternatives_never_copy_heredoc_openers() -> Result<()> {
    for value in ["abc", "abc #{n}"] {
        let source = format!(
            "def check(n)\n  wrap([String(<<~SQL.strip), n << 1])\n    {value}\n  SQL\nend\ndef other\n  <<~SQL\n    next\n  SQL\nend"
        );
        let edits = generate("x.rb", &source, false)?;
        let find = |op: &str| edits.iter().position(|m| m.operator == op).unwrap();
        let strip = find("MethodExpression");
        let shift = find("BitwiseOperator");
        let (ruby, placed) =
            instrument_partial(&source, &[(strip, &edits[strip]), (shift, &edits[shift])]).unwrap();
        assert_eq!(placed, HashSet::from([shift]), "{ruby}");
        assert_eq!(ruby.matches("<<~SQL").count(), 2);
    }
    Ok(())
}

#[test]
fn activation_matches_isolated_mutants() {
    let src = r##"def check(x) = (x >= 18 && x < 21) && "age " "#{x + 1}""##;
    let edits = generate("a.rb", src, false).unwrap();
    let instrumented = instrument(src, &edits.iter().enumerate().collect::<Vec<_>>()).unwrap();
    assert_eq!(
        instrumented.matches("::ENV['RMT_ACTIVE']").count(),
        edits.len()
    );
    let mut script = format!("{instrumented}\noriginal = method(:check)\n");
    for (i, edit) in edits.iter().enumerate() {
        let mut changed = src.to_owned();
        changed.replace_range(edit.start..edit.end, &edit.replacement);
        script.push_str(&format!("{changed}\nENV['RMT_ACTIVE']='{i}'\n[0,17,18,20,21,22].each {{ |x| raise '{i}' unless original.call(x) == check(x) }}\n"));
    }
    script
        .push_str("ENV.delete('RMT_ACTIVE'); raise unless original.call(18) && !original.call(21)");
    let out = Command::new("ruby").args(["-e", &script]).output().unwrap();
    assert!(
        out.status.success(),
        "{}\n{script}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn operator_switches_preserve_ruby_precedence() -> Result<()> {
    let mut script = String::new();
    for (expr, op, index) in [
        ("true && false && false", "&&", 0),
        ("true && false && false && false", "&&", 0),
        ("(true && false) && false", "&&", 0),
        ("true || false && false && raise", "&&", 0),
        ("1 & 2 & 4", "&", 0),
        ("1 ^ 3 & 1", "&", 0),
        ("2 ** 3 ** 2", "**", 1),
        ("12 / 3 ** 2", "**", 0),
        ("12 / -3 ** 2", "**", 0),
    ] {
        let source = format!("def check = {expr}");
        let edits = generate("a.rb", &source, false)?;
        let edit = edits
            .iter()
            .filter(|m| &source[m.start..m.end] == op)
            .nth(index)
            .unwrap();
        let ruby = instrument(&source, &[(0, edit)]).unwrap();
        if expr.starts_with("true ||") {
            assert!(ruby.starts_with("def check = true || "), "{ruby}");
        }
        let mut changed = source.clone();
        changed.replace_range(edit.start..edit.end, &edit.replacement);
        script.push_str(&format!(
            "{ruby}\nactual = check\n{changed}\nraise '{expr}' unless actual == check\n"
        ));
    }
    // A multiline parent cannot host a switch. Leave this edit for fresh Ruby.
    let source = "def check = true && false &&\n  false";
    let edits = generate("a.rb", source, false)?;
    let first = edits
        .iter()
        .find(|m| m.operator == "LogicalOperator")
        .unwrap();
    assert!(instrument(source, &[(0, first)]).is_none());

    let out = Command::new("ruby")
        .env("RMT_ACTIVE", "0")
        .args(["-e", &script])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn erb_switches_keep_the_heredoc_opening_line_intact() -> Result<()> {
    for expression in ["[<<~SQL.strip, 1].join", "render(<<~SQL) if n > 1"] {
        let src = format!("<%= {expression}\n  SELECT\nSQL\n%><%= 2 %>");
        let edits = generate("query.html.erb", &src, true)?;
        let numbers: Vec<_> = edits
            .iter()
            .filter(|m| m.operator == "NumericLiteral")
            .enumerate()
            .collect();
        assert_eq!(numbers.len(), 2);
        let (template, markers) = instrument_erb(&src, &numbers)?.unwrap();
        assert_eq!(
            markers.iter().map(|m| m.0).collect::<Vec<_>>(),
            [1],
            "{template}"
        );
        assert!(template.contains(expression));
    }
    Ok(())
}

#[test]
fn erb_compiler_maps_only_original_tags() {
    let src =
        "é >= <%# ignored >= %><%%= x >= y %><% if age >= 18 %><%= x >= 2 %><%= x >= 2 %><% end %>";
    let edits = generate("views/_age.html.erb", src, true).unwrap();
    let starts: Vec<_> = edits
        .iter()
        .filter(|m| m.operator == "EqualityOperator" && m.replacement == ">")
        .map(|m| m.start)
        .collect();
    assert_eq!(
        starts,
        src.match_indices(">=")
            .skip(3)
            .map(|(i, _)| i)
            .collect::<Vec<_>>()
    );
    let mut changed = src.to_string();
    changed.replace_range(starts[1]..starts[1] + 2, ">");
    validate_erb(&changed).unwrap();
    assert!(validate_erb("<% if x %>").is_err());
}

#[test]
fn rails_inheritance_aliases_and_scoped_receivers() {
    let src = "class Account < ApplicationRecord; end\nclass Admin < Account; end\nPerson = Admin\nPerson.where(active: true).joins(:posts).order(id: :asc)";
    assert_edit(
        src,
        "app/models/account.rb",
        "RailsJoins",
        "joins",
        "left_joins",
    );
    assert_edit(
        src,
        "app/models/account.rb",
        "RailsOrderDirection",
        ":asc",
        ":desc",
    );
    let unrelated = "class Account < ApplicationRecord; def f(repo); repo.where(active: true).order(id: :asc); end; end";
    assert!(
        !generate("x.rb", unrelated, true)
            .unwrap()
            .iter()
            .any(|m| m.operator.starts_with("Rails"))
    );
    let concern = "module Published; extend ActiveSupport::Concern; included do; validates :title, presence: true; end; end";
    assert_edit(
        concern,
        "app/models/concerns/published.rb",
        "RailsValidates",
        "validates :title, presence: true",
        "nil",
    );
    assert!(
        !generate("lib/other.rb", concern, true)
            .unwrap()
            .iter()
            .any(|m| m.operator.starts_with("Rails"))
    );
    assert_edit(
        "class UserJob < ApplicationJob; retry_on IOError, attempts: 5; end",
        "job.rb",
        "RailsRetryAttempts",
        "5",
        "1",
    );
    assert_edit(
        "class Invoice; include ActiveModel::Validations; validates :number; end",
        "invoice.rb",
        "RailsValidates",
        "validates :number",
        "nil",
    );
}

#[test]
fn partial_switches_preserve_short_circuit_evidence() -> Result<()> {
    let source = "def eligible(enabled, age)\n  audit()\n  enabled && age >= 18\nend\n";
    let edits = generate("age.rb", source, false)?;
    let list = edits.iter().enumerate().collect::<Vec<_>>();
    assert!(instrument(source, &list).is_none());
    let (ruby, placed) = instrument_partial(source, &list).unwrap();
    let find = |op: &str| edits.iter().position(|m| m.operator == op).unwrap();
    assert!(!placed.contains(&find("MethodBody")));
    let comparison = find("EqualityOperator");
    assert!(placed.contains(&comparison));
    let marker = format!("::ENV['RMT_ACTIVE'] == '{comparison}'");
    let col = ruby.lines().nth(2).unwrap().find(&marker).unwrap();
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("age.rb");
    std::fs::write(&file, ruby)?;
    let out=Command::new("ruby").env_remove("RMT_ACTIVE").args(["-rcoverage","-e",r#"
        def audit; end
        file = File.realpath(ARGV[0])
        Coverage.start(branches: true)
        load file
        hits = lambda do
          branches = Coverage.peek_result.fetch(file).fetch(:branches)
          key = branches.keys.find { |kind, _, line, col, *| kind == :if && line == 3 && col == ARGV[1].to_i }
          branches.fetch(key).values.sum
        end
        raise if eligible(false, 18) || hits.call != 0
        raise unless eligible(true, 18) && hits.call == 1
        ENV["RMT_ACTIVE"] = ARGV[2]
        raise if eligible(true, 18)
    "#]).arg(file).arg(col.to_string()).arg(comparison.to_string()).output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn expression_context_and_constructor_rules() {
    for (src, id, old, new) in [
        ("-price", "UnaryOperator", "-", "+"),
        ("+price", "UnaryOperator", "+", "-"),
        ("-42", "UnaryOperator", "-", "+"),
        ("a < b", "ConditionalExpression", "a < b", "false"),
        ("x && a == b", "ConditionalExpression", "a == b", "true"),
        ("x || a == b", "ConditionalExpression", "a == b", "false"),
        ("until ok; run; end", "ConditionalExpression", "ok", "true"),
        (
            "for n in items; puts n; end",
            "ConditionalExpression",
            "items",
            "[]",
        ),
        (
            "case x; when 1; yes; end",
            "ConditionalExpression",
            "yes",
            "nil",
        ),
        (
            "case x; in Integer if check; ok; end",
            "ConditionalExpression",
            "check",
            "false",
        ),
        ("value rescue 0", "Rescue", "value rescue 0", "value"),
        ("Array.new(3)", "ArrayDeclaration", "Array.new(3)", "[]"),
        ("Array(source)", "ArrayDeclaration", "Array(source)", "[]"),
        ("Regexp.new('a{2,5}')", "Regex", "2", "1"),
        ("Regexp.compile('^abc')", "Regex", "^", ""),
    ] {
        assert_edit(src, "app.rb", id, old, new)
    }
    for src in [
        "require_relative 'app'",
        "load 'app'",
        "require 'foo'",
        "autoload :A, 'a'",
    ] {
        assert!(generate("app.rb", src, false).unwrap().is_empty(), "{src}")
    }
    let src = "while a < b; step; end";
    assert!(
        !generate("app.rb", src, false)
            .unwrap()
            .iter()
            .any(|m| m.operator == "ConditionalExpression" && m.replacement == "true")
    );
}

#[test]
fn regex_tokens_do_not_mutate_escape_payloads_or_suffixes() -> Result<()> {
    for source in [
        r"/\u{61}\x41\\d\?\*\+\^\$/",
        r"/\./m",
        r"/\ /x",
        r"/(?# ?*+^$)abc/",
        r"/(?<name>a)\k<name>/",
        r#"Regexp.new("\\d")"#, // Ruby string unescaping changes byte positions.
        r"Regexp.new('abc+', Regexp::EXTENDED)",
    ] {
        let edits = generate("pattern.rb", source, false)?;
        assert!(
            !edits.iter().any(|m| m.operator == "Regex"),
            "{source}: {edits:?}"
        );
    }
    for (source, expected) in [
        (r"/\d/ixm", vec![("d", "D")]),
        (r"/[[:alpha:]*+?$]/", vec![("[", "[^")]),
        (r"/[^a-z]/", vec![("[^", "[")]),
        (r"/\p{Lu}\P{Nd}/", vec![("p", "P"), ("P", "p")]),
        (
            r"/a??b+?c*?d++e*+f?+/",
            vec![
                ("??", ""),
                ("+?", ""),
                ("*?", ""),
                ("++", ""),
                ("*+", ""),
                ("?+", ""),
            ],
        ),
        (r"/a{1}/", vec![("1", "0")]),
        (r"/a{2,4}?/", vec![("{2,4}?", ""), ("2", "1")]),
        (r"/a{,4}/", vec![("{,4}", "")]),
        (
            r"/(?<=a)b(?=c)(?!d)(?<!x)/",
            vec![("=", "!"), ("=", "!"), ("!", "="), ("!", "=")],
        ),
        (r"/é .b/imx", vec![("i", ""), ("m", ""), ("x", "")]),
        ("/a # $^?+*\nb/x", vec![]),
    ] {
        let edits = generate("pattern.rb", source, false)?;
        let actual = edits
            .iter()
            .filter(|m| m.operator == "Regex")
            .map(|m| (&source[m.start..m.end], m.replacement.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "{source}");
    }
    Ok(())
}

#[test]
fn regex_mutations_change_real_ruby_matches() -> Result<()> {
    let mut script = String::new();
    for (source, old, new, value) in [
        (r"/\p{Lu}/", "p", "P", "A"),
        (r"/[\d]/", "d", "D", "3"),
        (r"/[^abc]/", "[^", "[", "a"),
        (r"/a(?=b)/", "=", "!", "ab"),
        (r"/(?<!x)a/", "!", "=", "xa"),
        (r"/a{2,4}?/", "{2,4}?", "", "a"),
        (r"/^a++b/", "++", "", "aab"),
        (r"/a.b/m", "m", "", "a\\nb"),
        (r"/abc/i", "i", "", "ABC"),
        (r"/a b/x", "x", "", "ab"),
        (r"Regexp.new('\d+')", "d", "D", "4"),
    ] {
        let edits = generate("pattern.rb", source, false)?;
        let edit = edits
            .iter()
            .find(|m| {
                m.operator == "Regex" && &source[m.start..m.end] == old && m.replacement == new
            })
            .unwrap();
        let mut changed = source.to_owned();
        changed.replace_range(edit.start..edit.end, new);
        script.push_str(&format!(
            "raise if {source}.match?(\"{value}\") == {changed}.match?(\"{value}\")\n"
        ));
    }
    let out = Command::new("ruby").args(["-e", &script]).output()?;
    assert!(
        out.status.success(),
        "{}\n{script}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn erb_uses_project_bundle_when_present() -> Result<()> {
    let root = tempfile::tempdir()?;
    assert_eq!(erb_command(root.path()).get_args().len(), 0);
    std::fs::write(root.path().join("Gemfile"), "")?;
    assert_eq!(
        erb_command(root.path()).get_args().next().unwrap(),
        "-rbundler/setup"
    );
    Ok(())
}

#[test]
fn erb_probe_coordinates_are_compiled_and_line_sensitive() -> Result<()> {
    let src = "é <%= 3 > 1 ? 'yes' : 'no' %>";
    let edits = generate("show.html.erb", src, true)?;
    let strings: Vec<_> = edits
        .iter()
        .filter(|m| m.operator == "StringLiteral")
        .enumerate()
        .collect();
    let (template, markers) = instrument_erb(src, &strings)?.unwrap();
    let (compiled, _) = compile_erb(&template)?;
    assert_eq!(markers.len(), 2);
    for (id, line, col) in markers {
        assert_eq!(col, 0);
        assert!(
            compiled
                .lines()
                .nth(line - 1)
                .unwrap()
                .starts_with(&format!("::ENV['RMT_ACTIVE'] == '{id}' ?"))
        );
    }
    assert!(instrument_erb(&format!("{src}<%= __LINE__ %>"), &strings).is_err());
    Ok(())
}

#[test]
fn rails_aliases_follow_lexical_scope_and_shadowing() -> Result<()> {
    let src = "module A
  Model = ApplicationRecord
  module Inner
    Model.where(a: 1)
  end
end
module B
  class Model; end
  Model.where(b: 2)
  ::A::Model.where(c: 3)
end
Model.where(d: 4)
class A::Record < ApplicationRecord; end
module A
  class Record
    where(e: 5)
  end
end";
    let calls: Vec<_> = generate("app/models/a.rb", src, true)?
        .into_iter()
        .filter(|m| m.operator == "RailsWhere")
        .map(|m| src[m.start..].lines().next().unwrap())
        .collect();
    assert_eq!(calls, ["where(a: 1)", "where(c: 3)", "where(e: 5)"]);
    Ok(())
}

#[test]
fn safe_reads_keep_the_outermost_active_nil_edit() {
    let src = "def label(x)\n  x.name&.strip&.size\nend";
    let chain = "x.name&.strip&.size";
    for excluded in ["", "MethodBody", "CallExpression"] {
        let edits = generate_filtered("x.rb", src, false, Version::CRuby4_0, |edits| {
            edits.retain(|m| m.operator != excluded);
            Ok(())
        })
        .unwrap();
        let nils: Vec<_> = edits.iter().filter(|m| m.replacement == "nil").collect();
        assert_eq!(nils.len(), 1, "{edits:?}");
        assert_eq!(
            &src[nils[0].start..nils[0].end],
            if excluded == "MethodBody" {
                "x.name&.strip"
            } else {
                chain
            }
        );
        assert_eq!(
            edits
                .iter()
                .filter(|m| m.operator == "OptionalChaining")
                .count(),
            2
        );
    }

    let src = "def label(x)\n  result = x.name&.strip&.size\nend";
    let mut variants = vec![];
    let edits = generate_filtered("x.rb", src, false, Version::CRuby4_0, |edits| {
        for m in edits
            .iter()
            .filter(|m| m.operator == "CallExpression" && m.replacement == "nil")
        {
            let mut variant = src.to_owned();
            variant.replace_range(m.start..m.end, "nil");
            variants.push(variant);
        }
        edits.retain(|m| &src[m.start..m.end] != "x.name&.strip");
        Ok(())
    })
    .unwrap();
    assert_eq!(variants.len(), 3);
    assert!(
        !edits
            .iter()
            .any(|m| m.replacement == "nil" && &src[m.start..m.end] == "x.name")
    );
    assert!(
        edits
            .iter()
            .any(|m| m.replacement == "nil" && &src[m.start..m.end] == chain)
    );
    let mut script = String::from(
        "x = Object.new\ndef x.name; $calls << :name; self; end\ndef x.strip; $calls << :strip; self; end\ndef x.size; $calls << :size; 42; end\n",
    );
    script.push_str(src);
    script.push_str(
        "\n$calls = []\nraise unless label(x) == 42 && $calls == [:name, :strip, :size]\n",
    );
    for variant in variants {
        script.push_str(&variant);
        script.push_str("\n$calls = []\nraise unless label(x).nil? && $calls.empty?\n");
    }
    assert!(
        std::process::Command::new("ruby")
            .args(["-e", &script])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn safe_reads_preserve_distinct_or_unpaired_receiver_edits() {
    // defined?(nil&.strip) returns nil, whereas defined?(nil) returns "nil".
    let defined = "defined?(x.name&.strip)";
    for span in ["x.name", "x.name&.strip"] {
        assert_edit(defined, "x.rb", "CallExpression", span, "nil");
    }
    for src in [
        "x.name.strip",
        "x.name&.strip(saved = work)",
        "x.name&.strip { work }",
        "-> { x.name&.strip(_1) }",
        "-> { x.name&.strip(it) }",
        "x.name&.value = work",
        "result = x.name&.\n strip\nputs __LINE__",
        "result = x.name&.\n strip\ncaller_locations(0, 1).first.lineno",
        "# RMT disable next-line MethodBody\ndef label(x) = x.name&.strip",
    ] {
        assert_edit(src, "x.rb", "CallExpression", "x.name", "nil");
    }
}

#[test]
fn false_defaults_require_direct_tests_and_literal_branches() {
    for (arg, operator, body) in [
        ("x: false", "KeywordDefault", "x ? :old : :new"),
        ("x = false", "DefaultArgument", "unless x; 1; else; 2; end"),
        ("x: false", "KeywordDefault", "if x; :a; elsif x; :b; end"),
    ] {
        let src = format!("def f({arg}); {body}; end");
        assert_edit(&src, "f.rb", "BooleanLiteral", "false", "true");
        assert!(
            !generate("f.rb", &src, true)
                .unwrap()
                .iter()
                .any(|m| m.operator == operator),
            "{src}"
        );
    }
    for body in [
        "x",
        "x ? x : nil",
        "use(x)",
        "x == false",
        "x ? :a : super",
        "x ? :a : binding",
        "eval('x') if x",
        "-> { x }",
        "items.map { |x| x }",
        "x = true; :a if x",
        "x && :a",
        ":unused",
    ] {
        assert_edit(
            &format!("def f(x: false); {body}; end"),
            "f.rb",
            "KeywordDefault",
            "false",
            "nil",
        );
    }
    assert_edit(
        "def f(x = false, y = x); x ? 1 : 2; end",
        "f.rb",
        "DefaultArgument",
        "false",
        "nil",
    );
}
