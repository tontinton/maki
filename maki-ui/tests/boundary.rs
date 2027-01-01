//! maki-ui is to fold events, draw and send commands, without a word on which host runs a
//! session. The tables hold what is left until then. A number in them may only go down.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const GREW: &str = "may only shrink. Let the host do it, the same way for local and remote tabs";
const SHRANK: &str = "shrank, good. Lower it in the table, or write the new name if it got one";
const OTHER_CRATES: &str = "take a crate that is gone out of CRATES, and add none";
const NEW_NAME: &str = "only asks where the host is. Do without it, or list it for one it replaces";

/// Our crates in `[dependencies]`, and how many names of each the product has. In how many files
/// does not matter, or nobody could split one.
const CRATES: &[(&str, usize)] = &[
    ("maki-agent", 57),
    ("maki-config", 28),
    ("maki-highlight", 22),
    ("maki-lua", 71),
    ("maki-markdown", 18),
    ("maki-protocol", 139),
    ("maki-providers", 27),
    ("maki-storage", 37),
];

/// What it takes to run or to store a session, and how many product files name each. Only a host
/// does either, and maki-server is no dependency. The one file is the login picker, which signs
/// in on this machine.
const OF_A_HOST: &[(&str, usize)] = &[
    ("StoredSession", 0),
    ("AppSession", 0),
    ("SessionClaim", 0),
    ("SessionMailbox", 0),
    ("PermissionManager", 0),
    ("AgentEvent", 0),
    ("maki_storage::auth", 1),
];

/// How often product code tells a host in this process from another one: by what it shares
/// with that, by the name the screen has only for another one, and by what needs the first. Not
/// seen are a flag copied into a local, and a bool from outside. `Needs::OwnHost` alone may grow,
/// by one for a command that comes with a merge of main.
const WHERE_THE_HOST_IS: &[(&str, usize)] = &[
    (".own_host", 22),
    (".client.host", 2),
    (".link.host", 2),
    ("Needs::OwnHost", 8),
    (".meets(", 4),
];

const TEST_ONLY: [&str; 2] = ["#[cfg(test)]", "#[cfg(all(test"];
/// How rustfmt closes an item of several lines, at the indent it began with.
const ITEM_ENDS: [&str; 5] = ["}", "};", "},", ")", ");"];

/// `source` without comments, indents and what only tests build.
fn product(source: &str) -> String {
    let mut lines = source.lines();
    let mut kept = String::new();
    while let Some(line) = lines.next() {
        let code = line.trim_start();
        if !TEST_ONLY.iter().any(|only| code.starts_with(only)) {
            let code = code.split("//").next().unwrap_or_default();
            kept.extend([code.trim_end(), "\n"]);
            continue;
        }
        let indent = &line[..line.len() - code.len()];
        let item = lines.find(|line| !line.trim_start().starts_with(['#', '/']));
        // Nothing comes behind the tests, and the scripts in them can end like an item.
        if item.is_some_and(|item| item.contains("mod ") && item.ends_with('{')) {
            break;
        }
        if item.is_some_and(|item| !item.ends_with([';', ',', '}'])) {
            let mut ends = lines.by_ref().filter_map(|line| line.strip_prefix(indent));
            assert!(ends.any(|end| ITEM_ENDS.contains(&end)), "endless {item:?}");
        }
    }
    kept
}

/// The product code of `file` and of each module declared in it, whose files lie in `dir`.
fn read(file: &Path, dir: &Path, files: &mut Vec<String>) {
    let source = fs::read_to_string(file);
    let code = product(&source.unwrap_or_else(|error| panic!("{}: {error}", file.display())));
    let declared = code.lines().filter_map(|line| {
        let (before, name) = line.strip_suffix(';')?.rsplit_once("mod ")?;
        (before.is_empty() || before.starts_with("pub")).then_some(name)
    });
    for name in declared {
        let inside = dir.join(name);
        let flat = inside.with_extension("rs");
        let nested = inside.join("mod.rs");
        read(if flat.exists() { &flat } else { &nested }, &inside, files);
    }
    files.push(code);
}

fn product_files() -> Vec<String> {
    let src = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut files = Vec::new();
    read(&src.join("lib.rs"), src, &mut files);
    files
}

/// Whole words only, and a name without its `(` is no call.
fn count(code: &str, name: &str) -> usize {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let is_whole = |at: usize| {
        let (before, after) = (&code[..at], &code[at + name.len()..]);
        !(name.starts_with(is_word) && before.ends_with(is_word)
            || name.ends_with(is_word) && after.starts_with(|c: char| is_word(c) || c == '('))
    };
    let found = code.match_indices(name);
    found.filter(|(at, _)| is_whole(*at)).count()
}

fn files_with(files: &[String], name: &str) -> usize {
    files.iter().filter(|code| count(code, name) > 0).count()
}

/// What `files` name of the crate `of`, with its modules, in a path or in the braces of a `use`.
fn names_of(files: &[String], of: &str) -> usize {
    let path = format!("{}::", of.replace('-', "_"));
    let named = files.iter().flat_map(|code| code.split(&path).skip(1));
    let named = named.flat_map(|code| {
        let is_path = |c: char| c.is_alphanumeric() || "_:".contains(c);
        let mut end = code.find(|c| !is_path(c)).unwrap_or(code.len());
        if code[end..].starts_with('{') {
            end = code.find(';').unwrap_or(code.len());
        }
        code[..end].split(['{', '}', ',', ' ', '\n'])
    });
    let named = named.map(|name| name.trim_end_matches(':'));
    let named: BTreeSet<&str> = named.filter(|name| !name.is_empty()).collect();
    named.len()
}

fn check(table: &[(&str, usize)], count: impl Fn(&str) -> usize) {
    let differs = table.iter().filter_map(|(name, listed)| {
        let now = count(name);
        let advice = if now > *listed { GREW } else { SHRANK };
        (now != *listed).then(|| format!("`{name}` {listed} -> {now} {advice}"))
    });
    let differs: Vec<String> = differs.collect();
    assert!(differs.is_empty(), "{}", differs.join("\n"));
}

#[test]
fn the_ui_names_no_more_logic_than_before() {
    let mut named: Vec<&str> = include_str!("../Cargo.toml")
        .split("\n[")
        .filter_map(|section| section.split_once("dependencies]"))
        .filter(|(kind, _)| !kind.ends_with("dev-"))
        .flat_map(|(_, crates)| crates.lines())
        .filter_map(|line| Some(line.split_once(" =")?.0))
        .filter(|name| name.starts_with("maki-"))
        .collect();
    named.sort_unstable();
    let listed: Vec<&str> = CRATES.iter().map(|(name, _)| *name).collect();
    assert_eq!(named, listed, "{OTHER_CRATES}");

    let files = product_files();
    check(CRATES, |name| names_of(&files, name));
}

#[test]
fn the_ui_can_neither_run_nor_store_a_session() {
    let files = product_files();
    check(OF_A_HOST, |name| files_with(&files, name));
}

#[test]
fn no_more_code_asks_where_the_host_is() {
    let files = product_files();
    check(WHERE_THE_HOST_IS, |name| {
        files.iter().map(|code| count(code, name)).sum()
    });
}

/// Or one helper would hide the branches of all its callers. It is a function of a single
/// expression that answers with a `bool` or an `Option`.
#[test]
fn helpers_that_ask_where_the_host_is_are_listed() {
    let is_listed = |call: &str| WHERE_THE_HOST_IS.iter().any(|(name, _)| *name == call);
    let asks = |body: &str| {
        WHERE_THE_HOST_IS
            .iter()
            .any(|(name, _)| count(body, name) > 0)
    };
    for code in product_files() {
        for function in code.split("fn ").skip(1) {
            let (head, body) = function.split_once('{').unwrap_or_default();
            let answers = head.contains("-> Option<") || head.trim_end().ends_with("-> bool");
            let name = head.split(['(', '<']).next().unwrap_or_default();
            let is_helper = answers && !body.contains(';') && asks(body);
            assert!(
                !is_helper || is_listed(&format!(".{name}(")),
                "`{name}` {NEW_NAME}"
            );
        }
    }
}
