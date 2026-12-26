local fr = require("@maki/fuzzy_replace")
local th = require("@maki/test_helpers")

local case = th.case
local eq = th.eq
local has = th.has

local R = "REPLACED"
local NO_MATCH = fr.NO_MATCH
local MULTIPLE_MATCHES = fr.MULTIPLE_MATCHES
local EMPTY_OLD_STRING = fr.EMPTY_OLD_STRING

-- fuzzy_replace unit tests

case("exact_match", function()
  local result = fr.replace("fn foo() {}\nfn bar() {}", "fn foo() {}", R, false)
  has(result, R)
end)

case("exact_match_keeps_the_trailing_newline_state", function()
  local kept = fr.replace("aaa\nbbb\n", "bbb", R, false)
  eq(kept, "aaa\n" .. R .. "\n")
  local bare = fr.replace("aaa\nbbb", "bbb", R, false)
  eq(bare, "aaa\n" .. R)
end)

case("only_span_fuzzy_matches_are_reported_as_approximate", function()
  local _, _, exact = fr.replace("fn foo() {}", "fn foo() {}", R, false)
  eq(exact, false)
  local _, _, collapsed = fr.replace("let   x  =   1;", "let x = 1;", R, false)
  eq(collapsed, false)
  local _, _, indented = fr.replace("    fn f() {}", "fn f() {}", R, false)
  eq(indented, false)
  local _, _, escaped = fr.replace('let s = "hello\nworld";', 'let s = "hello\\nworld";', R, false)
  eq(escaped, false)
  local _, _, anchored = fr.replace(
    "fn h() {\n    validate();\n    process();\n    save();\n    log();\n    respond();\n}",
    "fn h() {\n    validate();\n    WRONG();\n    save();\n    log();\n    respond();\n}",
    R,
    false
  )
  eq(anchored, true)
end)

case("trimmed_boundary", function()
  local result = fr.replace("fn foo() {}", "\nfn foo() {}\n", R, false)
  has(result, R)
end)

case("boundary_trimmed_edits_keep_their_indentation", function()
  local result = fr.replace("foo:\n  bar\nbaz", "\nfoo:\n  bar\n", "\nfoo:\n  qux\n", false)
  eq(result, "\nfoo:\n  qux\n\nbaz")
end)

case("different_indentation", function()
  local result = fr.replace("    fn f() {\n        bar();\n    }", "fn f() {\n    bar();\n}", R, false)
  has(result, R)
end)

case("fuzzy_match_reindents_new_string", function()
  local content = "class Foo\n  def bar\n    baz(\n      a,\n    )\n  end\nend\n"
  local old = "def bar\n  baz(\n    a,\n  )\nend"
  local new = "def bar\n  baz(\n    a,\n    b,\n  )\nend"
  local result = fr.replace(content, old, new, false)
  eq(result, "class Foo\n  def bar\n    baz(\n      a,\n      b,\n    )\n  end\nend\n")
end)

case("reindent_ignores_new_string_own_indentation", function()
  local content = "class A\n  def f\n    x\n  end\nend\n"
  local old = "def f\n  x\nend"
  local new = "  def f\n    y\n  end"
  local result = fr.replace(content, old, new, false)
  eq(result, "class A\n  def f\n    y\n  end\nend\n")
end)

case("reindent_converts_spaces_to_tabs", function()
  local content = "\tfn f() {\n\t\tif x {\n\t\t\tg();\n\t\t}\n\t}"
  local old = "fn f() {\n    if x {\n        g();\n    }\n}"
  local new = "fn f() {\n    if x {\n        h();\n    }\n}"
  local result = fr.replace(content, old, new, false)
  eq(result, "\tfn f() {\n\t\tif x {\n\t\t\th();\n\t\t}\n\t}")
end)

case("reindent_leaves_a_correct_new_string_alone", function()
  local content = "def f():\n    a = 1 \n    return a\n"
  local old = "    a = 1\n    return a"
  local new = "    a = 1\n    return a\n\n\ndef g():\n    return 2"
  local result = fr.replace(content, old, new, false)
  eq(result, "def f():\n    a = 1\n    return a\n\n\ndef g():\n    return 2\n")
end)

-- A replacement that adds a nesting level uses a column the file has never
-- shown, so the "every column is a file column" test cannot recognise the
-- frame on its own and the whole block used to sink a level.
case("reindent_leaves_a_file_frame_new_string_that_adds_a_level_alone", function()
  local content = "def f():\n    if x:\n        a()\n    return 1\n"
  local new = "    if x:\n        if y:\n            a()"
  local result = fr.replace(content, "if x:\na()", new, false)
  eq(result, "def f():\n    if x:\n        if y:\n            a()\n    return 1\n")
end)

case("reindent_still_rebases_a_model_frame_new_string_that_adds_a_level", function()
  local content = "def f():\n    if x:\n        a()\n    return 1\n"
  local new = "if x:\n    if y:\n        a()"
  local result = fr.replace(content, "if x:\na()", new, false)
  eq(result, "def f():\n    if x:\n        if y:\n            a()\n    return 1\n")
end)

-- Bases agree here, so only the columns tell the frames apart: the file's own
-- widths are already in `new_string`, nothing to correct.
case("reindent_leaves_a_file_frame_new_string_alone_when_only_widths_drifted", function()
  local content = "if x:\n    a()\n"
  local result = fr.replace(content, "if x:\n  a()", "if x:\n    a()\n    b()", false)
  eq(result, "if x:\n    a()\n    b()\n")
end)

case("reindent_widens_inner_levels_when_the_base_column_is_shared", function()
  local content = "if x:\n    a()\n"
  local result = fr.replace(content, "if x:\n  a()", "if x:\n  a()\n  b()", false)
  eq(result, "if x:\n    a()\n    b()\n")
end)

-- Nothing in the file shows an eight or twelve space column, so the base column
-- is the only thing left that can recognise the file's own frame, and a drift
-- that is itself two levels deep must not talk it out of that.
case("reindent_leaves_a_file_frame_new_string_that_adds_a_level_below_the_deepest_alone", function()
  local content = "def f():\n    if x:\n        a()\n    return 1\n"
  local new = "    if x:\n        if y:\n            a()"
  local result = fr.replace(content, "  if x:\n    a()", new, false)
  eq(result, "def f():\n    if x:\n        if y:\n            a()\n    return 1\n")
end)

case("reindent_leaves_a_line_that_exits_the_block_alone", function()
  local content = "def f():\n    a = 1\n    return a\n"
  local new = "  a = 1\n  return a\n\n\ndef g():\n  return 2"
  local result = fr.replace(content, "  a = 1\n  return a", new, false)
  eq(result, "def f():\n    a = 1\n    return a\n\n\ndef g():\n    return 2\n")
end)

case("reindent_keeps_the_block_when_a_column_zero_line_is_dropped", function()
  local content = "def f():\n    a = 1\n# TODO\n    b = 2\n"
  local old = "  a = 1\n# TODO\n  b = 2"
  local result = fr.replace(content, old, "  a = 1\n  b = 2", false)
  eq(result, "def f():\n    a = 1\n    b = 2\n")
end)

case("reindent_takes_its_widths_from_the_block_not_the_file", function()
  local content = 'M = """\n\tgcc x.c\n"""\n\ndef g():\n    if x:\n        foo()\n'
  local old = "  if x:\n    foo()"
  local result = fr.replace(content, old, "  if x:\n    foo()\n    baz()", false)
  eq(result, 'M = """\n\tgcc x.c\n"""\n\ndef g():\n    if x:\n        foo()\n        baz()\n')
end)

case("reindent_leaves_a_midline_match_alone", function()
  local result = fr.replace("    let x = compute(a,  b);", "compute(a, b)", "compute(c, d)", false)
  eq(result, "    let x = compute(c, d);")
end)

case("reindent_applies_to_every_replaced_occurrence", function()
  local content = "  a();\n  b();\nx\n  a();\n  b();\n"
  local result = fr.replace(content, "a();\nb();", "a();\nc();\nb();", true)
  eq(result, "  a();\n  c();\n  b();\nx\n  a();\n  c();\n  b();\n")
end)

case("exact_match_keeps_new_string_indentation", function()
  local content = "  a\n  b\n"
  local result = fr.replace(content, "  a\n  b", "  a\n      b", false)
  eq(result, "  a\n      b\n")
end)

case("whitespace_collapsed", function()
  local result = fr.replace("let   x  =   1;", "let x = 1;", R, false)
  has(result, R)
end)

case("whitespace_substring", function()
  local result = fr.replace("    let   x  =   compute(a,  b);", "compute(a, b)", R, false)
  has(result, R)
end)

case("escaped_newline", function()
  local result = fr.replace('let s = "hello\nworld";', 'let s = "hello\\nworld";', R, false)
  has(result, R)
end)

case("escaped_tab", function()
  local result = fr.replace("col1\tcol2\tcol3", "col1\\tcol2\\tcol3", R, false)
  has(result, R)
end)

case("a_middle_that_is_half_stale_is_no_match", function()
  local _, err = fr.replace(
    "fn test() {\n    let x = 1;\n    let y = 2;\n}",
    "fn test() {\n    let x = 99;\n    let y = 2;\n}",
    R,
    false
  )
  eq(err, NO_MATCH)
end)

case("context_aware_partial_middle", function()
  local result = fr.replace(
    "fn h() {\n    validate();\n    process();\n    save();\n    log();\n    respond();\n}",
    "fn h() {\n    validate();\n    WRONG();\n    save();\n    log();\n    respond();\n}",
    R,
    false
  )
  has(result, R)
end)

case("no_match", function()
  local result, err = fr.replace("fn foo() {}", "MISSING", "x", false)
  eq(result, nil)
  eq(err, NO_MATCH)
end)

case("ambiguous_multiple_matches", function()
  local result, err = fr.replace("let x = 1;\nlet x = 1;", "let x = 1;", "x", false)
  eq(result, nil)
  eq(err, MULTIPLE_MATCHES)
end)

case("context_aware_skips_the_span_with_a_stale_middle", function()
  local content = "fn a() {\n    unrelated();\n}\nfn a() {\n    target();\n}"
  local result = fr.replace(content, "fn a() {\n    target();\n}", R, false)
  has(result, R)
  has(result, "unrelated()")
end)

case("leading_whitespace_disambiguates", function()
  local result = fr.replace("fn foo() {}\n  fn foo() {}", "  fn foo() {}", R, false)
  eq(result:sub(1, 11), "fn foo() {}")
  has(result, R)
end)

case("strip_common_indent_skips_blank_lines", function()
  local result = fr.replace("    a\n\n    b", "a\n\nb", R, false)
  has(result, R)
end)

case("content_shorter_than_the_old_string_is_no_match", function()
  local search = "fn test() {\n    body();\n}"
  for _, content in ipairs({
    "aaa\nbbb\nccc\nfn test() {",
    "fn test() {",
    "fn test() {\n}",
  }) do
    local result, err = fr.replace(content, search, "x", false)
    eq(result, nil)
    eq(err, NO_MATCH)
  end
end)

-- A stale old_string whose last line is a lone `}` used to anchor onto the
-- first `}` after its first line, splicing the whole new_string into that
-- short span and leaving the block's tail duplicated behind.
case("a_stale_block_end_does_not_anchor_a_shorter_span", function()
  local content = table.concat({
    "impl Widget {",
    "    fn tick(&mut self) {",
    "        let counter = self.ticks;",
    "        if counter > 0 {",
    "            return;",
    "        }",
    "        self.turn(counter);",
    "    }",
    "}",
    "",
  }, "\n")
  local search = table.concat({
    "    fn tick(&mut self) {",
    "        let counter = self.ticks;",
    "        if counter > 0 {",
    "            return;",
    "        }",
    "        self.turn(counter + self.spool());",
    "    }",
    "",
    "    fn stop(&mut self) {",
    "        self.motor.halt();",
    "    }",
  }, "\n")
  local result, err = fr.replace(content, search, R, false)
  eq(result, nil)
  eq(err, NO_MATCH)
end)

case("escape_normalized_also_fixes_new_string", function()
  local content = 'print("hello")'
  local old = 'print(\\"hello\\")'
  local new = 'print(\\"world\\")'
  local result = fr.replace(content, old, new, false)
  eq(result, 'print("world")')
end)

case("escape_normalized_new_string_with_replace_all", function()
  local content = 'say("a")\nsay("b")'
  local old = 'say(\\"a\\")'
  local new = 'say(\\"x\\")'
  local result = fr.replace(content, old, new, true)
  eq(result, 'say("x")\nsay("b")')
end)

case("replace_all_replaces_every_occurrence", function()
  local result = fr.replace("aXbXc", "X", "Y", true)
  eq(result, "aYbYc")
end)

case("empty_content_no_match", function()
  local result, err = fr.replace("", "x", "y", false)
  eq(result, nil)
  eq(err, NO_MATCH)
end)

-- An old_string that trims down to nothing used to match at every offset, so
-- replace_all spliced forever. A regression hangs here instead of failing.
case("degenerate_old_string_is_rejected", function()
  local vectors = {
    { "abc", "", false, EMPTY_OLD_STRING },
    { "abc", "", true, EMPTY_OLD_STRING },
    { "a\n\nb", "   ", true, NO_MATCH },
  }
  for _, v in ipairs(vectors) do
    local content, old, replace_all, expected_err = table.unpack(v)
    local msg = ("old_string=%q replace_all=%s"):format(old, tostring(replace_all))
    local result, err = fr.replace(content, old, "x", replace_all)
    eq(result, nil, msg)
    eq(err, expected_err, msg)
  end
end)

case("replace_all_no_occurrences", function()
  local result, err = fr.replace("abc", "xyz", "y", true)
  eq(result, nil)
  eq(err, NO_MATCH)
end)

case("replace_all_fuzzy_whitespace", function()
  local result = fr.replace("let  x = 1;\nlet  x = 1;", "let x = 1;", "let x = 2;", true)
  eq(result, "let x = 2;\nlet x = 2;")
end)

case("replace_all_multiline_repeated_block", function()
  local content = "fn f() {\n    a();\n}\nfn f() {\n    a();\n}"
  local result = fr.replace(content, "fn f() {\n    a();\n}", "fn g() {}", true)
  eq(result, "fn g() {}\nfn g() {}")
end)

case("lua_pattern_special_chars", function()
  local content = "assert(x % 2 == 0);\nfoo(a+b).bar;"
  local result = fr.replace(content, "assert(x % 2 == 0);", R, false)
  has(result, R)
  has(result, "foo(a+b).bar;")
end)

case("double_backslash_literal", function()
  local content = "path\\name"
  local result = fr.replace(content, "path\\\\name", R, false)
  has(result, R)
end)

case("replace_all_overlapping_patterns", function()
  local result = fr.replace("aaa", "aa", "b", true)
  eq(result, "ba")
end)

case("exact_match_wins_over_fuzzy", function()
  local content = "let x = 1;\nlet  x = 1;"
  local result = fr.replace(content, "let x = 1;", R, false)
  eq(result, R .. "\nlet  x = 1;")
end)

-- Two model columns of the same width map to different file columns here, so
-- the base is a real tie. Without a stable order the same edit can reindent one
-- way on one run and another way on the next, hence the repeat.
case("reindent_base_is_deterministic_when_indent_widths_tie", function()
  local content = "if x:\n    a()\n        b()\n"
  local old = "\ta()\n b()"
  local new = "    a()\n      c()"
  for _ = 1, 8 do
    eq(fr.replace(content, old, new, false), "if x:\n    a()\n      c()\n")
  end
end)

case("cjk_exact_match", function()
  local content = "// こんにちは世界\n// hello"
  local result = fr.replace(content, "// こんにちは世界", R, false)
  has(result, R)
  has(result, "hello")
end)

local replace_lines = require("edit_helpers").replace_lines
local insert_after = require("edit_helpers").insert_after
local preserve_line_endings = require("edit_helpers").preserve_line_endings

local function edit_lines(content, start_line, end_line, new_string)
  return preserve_line_endings(content, function(lf)
    return replace_lines(lf, start_line, end_line, new_string)
  end)
end

local function fuzzy_edit(content, old, new)
  return preserve_line_endings(content, function(lf)
    return fr.replace(lf, old, new, false)
  end)
end

case("replace_lines_range_replace_and_delete", function()
  local content = "aaa\nbbb\nccc\nddd\neee\n"

  local r1 = replace_lines(content, 2, 4, "XXX\nYYY")
  eq(r1, "aaa\nXXX\nYYY\neee\n")

  local r2 = replace_lines(content, 3, 3, "ZZZ")
  eq(r2, "aaa\nbbb\nZZZ\nddd\neee\n")

  local r3 = replace_lines(content, 2, 3, "")
  eq(r3, "aaa\nddd\neee\n")

  local _, e1 = replace_lines(content, 0, 1, "x")
  has(e1, "out of range")
  local _, e2 = replace_lines(content, 2, 6, "x")
  has(e2, "out of range")
  local _, e3 = replace_lines(content, 3, 2, "x")
  has(e3, "out of range")
end)

local shift_note = require("edit_helpers").shift_note

case("shift_note_says_how_far_the_lines_below_moved", function()
  local content = "aaa\nbbb\nccc\nddd\n"
  eq(shift_note(content, "aaa\nXXX\nYYY\nZZZ\nccc\nddd\n"), "lines after 2 shifted by +2")
  eq(shift_note(content, "aaa\nddd\n"), "lines after 3 shifted by -2")
  eq(shift_note(content, "TOP\naaa\nbbb\nccc\nddd\n"), "lines after 0 shifted by +1")
  eq(shift_note("a\r\nb\r\nc\r\n", "a\r\nc\r\n"), "lines after 2 shifted by -1")
end)

local last_line_note = require("edit_helpers").last_line_note

case("last_line_note_names_the_last_line_a_range_took", function()
  local content = "fn a() {\r\n    body();\r\n}\r\nfn b() {}\r\n"
  eq(last_line_note(content, 1, 3), 'line 3 was "}"')
  eq(last_line_note(content, 1, 2), 'line 2 was "body();"')
  eq(last_line_note(content, 2, 2), nil)
end)

case("shift_note_is_silent_when_no_line_below_moved", function()
  local content = "aaa\nbbb\nccc\n"
  eq(shift_note(content, "aaa\nXXX\nccc\n"), nil)
  eq(shift_note(content, "aaa\nbbb\nccc\nddd\n"), nil)
  eq(shift_note(content, "aaa\n"), nil)
end)

local STALE_MSG = "line numbers are stale"

case("replace_lines_accepts_the_expected_first_line", function()
  local content = "aaa\n  bbb\n\nddd\n"
  eq(replace_lines(content, 2, 2, "XXX", "bbb"), "aaa\nXXX\n\nddd\n")
  eq(replace_lines(content, 2, 2, "XXX", "\tbbb  "), "aaa\nXXX\n\nddd\n")
  eq(replace_lines(content, 3, 3, "XXX", ""), "aaa\n  bbb\nXXX\nddd\n")
end)

case("replace_lines_accepts_a_line_as_read_cut_it", function()
  local content = "aaa\n  a long line that read cut short\nccc\n"
  eq(replace_lines(content, 2, 2, "XXX", "a long line..."), "aaa\nXXX\nccc\n")

  local _, other_line = replace_lines(content, 1, 1, "XXX", "a long line...")
  has(other_line, "at line 2")
end)

case("replace_lines_bare_cut_marker_matches_only_itself", function()
  local content = "def f():\n    ...\nccc\n"
  eq(replace_lines(content, 2, 2, "XXX", "..."), "def f():\nXXX\nccc\n")

  local r, stale = replace_lines(content, 3, 3, "XXX", "...")
  eq(r, nil)
  has(stale, STALE_MSG)
end)

case("replace_lines_refuses_stale_line_numbers", function()
  local content = "aaa\nbbb\nccc\nbbb\nddd\n"

  local r1, shifted_down = replace_lines(content, 1, 1, "XXX", "bbb")
  eq(r1, nil)
  has(shifted_down, STALE_MSG)
  has(shifted_down, 'line 1 is "aaa", not "bbb"')
  has(shifted_down, "at line 2")

  local _, nearest_wins = replace_lines(content, 5, 5, "XXX", "bbb")
  has(nearest_wins, "at line 4")

  local _, moved_past_a_prefix = replace_lines("})\nxxx\n}\n", 1, 1, "XXX", "}")
  has(moved_past_a_prefix, "at line 3")

  local _, gone = replace_lines(content, 1, 1, "XXX", "zzz")
  has(gone, STALE_MSG)
  has(gone, "read the file again")

  local _, blank = replace_lines("aaa\n\n", 1, 1, "XXX", "")
  has(blank, "read the file again")

  local _, range_first = replace_lines(content, 9, 9, "XXX", "bbb")
  has(range_first, "out of range")
end)

case("replace_lines_mismatch_shows_where_long_lines_differ", function()
  local shared = "- [ ] `ci/affected.sh` treats any `Cargo.lock` change"
  local content = shared .. " as affecting everything\n" .. shared .. " às affecting nothing\n"

  local _, prefix = replace_lines(content, 1, 1, "XXX", shared)
  has(prefix, 'line 1 is "…` change as affecting everything", not "…` change"')
  has(prefix, "only the start of that line")

  local _, later = replace_lines(content, 1, 1, "XXX", shared .. " as affecting nothing")
  has(later, 'is "…fecting everything", not "…fecting nothing"')
  has(later, STALE_MSG)

  local _, inside_a_char = replace_lines(content, 2, 2, "XXX", shared .. " ás affecting nothing")
  has(inside_a_char, 'is "… change às affecting nothing", not "… change ás affecting nothing"')
end)

case("replace_lines_insert_mode", function()
  local content = "aaa\nbbb\nccc\n"

  local r1 = replace_lines(content, 1, nil, "ZZZ")
  eq(r1, "ZZZ\naaa\nbbb\nccc\n")

  local r2 = replace_lines(content, 2, nil, "XXX\nYYY")
  eq(r2, "aaa\nXXX\nYYY\nbbb\nccc\n")

  local r3 = replace_lines(content, 4, nil, "END")
  eq(r3, "aaa\nbbb\nccc\nEND\n")

  local _, e1 = replace_lines(content, 0, nil, "x")
  has(e1, "out of range")
  local _, e2 = replace_lines(content, 5, nil, "x")
  has(e2, "out of range")

  local r4 = replace_lines(content, 2, nil, "")
  eq(r4, "aaa\n\nbbb\nccc\n")
end)

case("insert_after_mode", function()
  local content = "aaa\nbbb\nccc\n"

  local r0 = insert_after(content, 0, "TOP")
  eq(r0, "TOP\naaa\nbbb\nccc\n")

  local r2 = insert_after(content, 2, "XXX\nYYY")
  eq(r2, "aaa\nbbb\nXXX\nYYY\nccc\n")

  local r3 = insert_after(content, 3, "END")
  eq(r3, "aaa\nbbb\nccc\nEND\n")

  local _, e1 = insert_after(content, -1, "x")
  has(e1, "out of range")
  local _, e2 = insert_after(content, 4, "x")
  has(e2, "out of range")
end)

case("edit_lines_keeps_crlf_line_endings", function()
  local content = "aaa\r\nbbb\r\nccc\r\n"
  eq(edit_lines(content, 2, 2, "XXX\nYYY"), "aaa\r\nXXX\r\nYYY\r\nccc\r\n")
  eq(edit_lines(content, 2, 3, ""), "aaa\r\n")
  eq(edit_lines(content, 1, nil, "TOP"), "TOP\r\naaa\r\nbbb\r\nccc\r\n")
end)

case("edit_lines_keeps_lf_line_endings", function()
  eq(edit_lines("aaa\nbbb\nccc\n", 2, 2, "XXX"), "aaa\nXXX\nccc\n")
end)

case("edit_lines_keeps_a_missing_trailing_newline", function()
  eq(edit_lines("aaa\r\nbbb", 1, 1, "XXX"), "XXX\r\nbbb")
  eq(edit_lines("aaa\nbbb", 1, 1, "XXX"), "XXX\nbbb")
end)

case("fuzzy_edit_keeps_crlf_line_endings", function()
  local content = "fn f() {\r\n    a();\r\n}\r\n"
  eq(fuzzy_edit(content, "    a();", "    b();\n    c();"), "fn f() {\r\n    b();\r\n    c();\r\n}\r\n")
end)

case("line_endings_follow_the_majority_when_mixed", function()
  eq(edit_lines("a\r\nb\r\nc\r\nd\n", 1, 1, "X"), "X\r\nb\r\nc\r\nd\r\n")
  eq(edit_lines("a\r\nb\nc\nd\n", 1, 1, "X"), "X\nb\nc\nd\n")
  eq(edit_lines("a\r\nb\n", 1, 1, "X"), "X\nb\n")
end)

th.report()
