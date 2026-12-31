//! A list of `maki.ui.pick`, read from Lua, and what a newer version of it changed.

use maki_agent::pick::{PickKey, PickList, PickPatch, PickRow, RowId, RowSplice, Then};
use maki_agent::{SnapshotSpan, SpanStyle};
use mlua::{LuaString, Result as LuaResult, Table, Value};

use super::buf::parse_style;
use super::text_pairs;
use super::wire::changed_lines;
use crate::api::util::convert::{TableExt, required};
use crate::key::Key;

pub(super) const PICK: &str = "pick";
const AFTER_ERR: &str = "pick: 'after' must be \"stay\", \"close\" or \"pick\"";
const PART_STYLE: &str = "dim";

/// The parts of a list that can change while it is open.
#[derive(Default)]
pub(super) struct Change {
    title: Option<String>,
    footer: Option<Vec<(String, String)>>,
    notice: Option<String>,
    cursor: Option<RowId>,
    rows: Option<Vec<PickRow>>,
}

impl Change {
    pub fn parse(opts: &Table) -> LuaResult<Self> {
        let footer: Option<Table> = opts.opt("footer")?;
        let cursor: Option<Table> = opts.opt("cursor")?;
        let rows: Option<Table> = opts.opt("rows")?;
        Ok(Self {
            title: opts.opt("title")?,
            footer: footer.map(text_pairs).transpose()?,
            notice: opts.opt("notice")?,
            cursor: cursor.map(|row| parse_id(&row)).transpose()?,
            rows: rows.map(|rows| parse_all(rows, parse_row)).transpose()?,
        })
    }

    /// Brings {list} up to date. `None` when it was already.
    pub fn apply(self, list: &mut PickList) -> Option<PickPatch> {
        let patch = PickPatch {
            title: swap(&mut list.title, self.title),
            footer: swap(&mut list.footer, self.footer),
            notice: swap(&mut list.notice, self.notice),
            cursor: swap(&mut list.cursor, self.cursor.map(Some)).flatten(),
            rows: self.rows.and_then(|rows| splice(&mut list.rows, rows)),
        };
        (patch != PickPatch::default()).then_some(patch)
    }
}

fn swap<T: Clone + PartialEq>(held: &mut T, new: Option<T>) -> Option<T> {
    let new = new.filter(|new| *new != *held)?;
    held.clone_from(&new);
    Some(new)
}

fn splice(held: &mut Vec<PickRow>, rows: Vec<PickRow>) -> Option<RowSplice> {
    let (gone, added) = changed_lines(held, &rows, 0);
    if gone.is_empty() && added.is_empty() {
        return None;
    }
    let splice = RowSplice {
        start: saturate(gone.start),
        end: saturate(gone.end),
        rows: rows[added].to_vec(),
    };
    *held = rows;
    Some(splice)
}

fn saturate(index: usize) -> u32 {
    index.try_into().unwrap_or(u32::MAX)
}

pub(super) fn parse_list(opts: &Table) -> LuaResult<PickList> {
    let keys: Option<Table> = opts.opt("keys")?;
    let mut list = PickList {
        query: opts.opt("query")?.unwrap_or_default(),
        keys: keys
            .map(|keys| parse_all(keys, parse_key))
            .transpose()?
            .unwrap_or_default(),
        says_moves: opts.opt_bool("says_moves").unwrap_or(false),
        ..PickList::default()
    };
    Change::parse(opts)?.apply(&mut list);
    Ok(list)
}

fn parse_all<T>(list: Table, parse: fn(&Table) -> LuaResult<T>) -> LuaResult<Vec<T>> {
    list.sequence_values::<Table>()
        .map(|entry| parse(&entry?))
        .collect()
}

fn parse_key(key: &Table) -> LuaResult<PickKey> {
    let after: Option<String> = key.opt("after")?;
    Ok(PickKey {
        key: canonical(&required::<String>(key, PICK, "key")?)?,
        then: match after.as_deref() {
            None | Some("stay") => Then::Stay,
            Some("close") => Then::Close,
            Some("pick") => Then::Pick,
            Some(_) => return Err(mlua::Error::runtime(AFTER_ERR)),
        },
        confirm: key.opt("confirm")?,
        prompt: key.opt("prompt")?,
    })
}

fn canonical(lhs: &str) -> LuaResult<String> {
    let key = Key::parse(lhs).map_err(mlua::Error::runtime)?;
    Ok(key.notation())
}

fn parse_id(row: &Table) -> LuaResult<RowId> {
    Ok(RowId {
        key: required(row, PICK, "key")?,
        nth: row.opt("nth")?.unwrap_or_default(),
    })
}

fn parse_row(row: &Table) -> LuaResult<PickRow> {
    let (icon, _) = parse_parts(row, "icon")?;
    let (detail, elastic) = parse_parts(row, "detail")?;
    let (section_detail, _) = parse_parts(row, "section_detail")?;
    let section: Option<LuaString> = row.opt("section")?;
    let confirm: Option<Table> = row.opt("confirm")?;
    let confirm = confirm.map(text_pairs).transpose()?.unwrap_or_default();
    Ok(PickRow {
        id: parse_id(row)?,
        label: required::<LuaString>(row, PICK, "label")?.to_string_lossy(),
        icon,
        detail,
        elastic,
        section: section.map(|section| section.to_string_lossy()),
        section_detail,
        depth: row.opt("depth")?.unwrap_or_default(),
        locked: row.opt("locked")?,
        confirm: confirm
            .into_iter()
            .map(|(key, question)| Ok((canonical(&key)?, question)))
            .collect::<LuaResult<_>>()?,
    })
}

/// A text, or a list of `{ text, style?, elastic? }`, with the index of the first elastic one.
fn parse_parts(row: &Table, field: &str) -> LuaResult<(Vec<SnapshotSpan>, Option<u8>)> {
    let list = match row.opt::<Value>(field)? {
        None => return Ok((Vec::new(), None)),
        Some(Value::Table(list)) => list,
        Some(_) => {
            let text: LuaString = row.get(field)?;
            return Ok((vec![part(&text, None)?], None));
        }
    };
    let mut elastic = None;
    let mut parts = Vec::new();
    for (i, entry) in list.sequence_values::<Table>().enumerate() {
        let entry = entry?;
        if elastic.is_none() && entry.opt_bool("elastic") == Some(true) {
            elastic = u8::try_from(i).ok();
        }
        let text: LuaString = entry.get(1)?;
        parts.push(part(&text, entry.opt(2)?)?);
    }
    Ok((parts, elastic))
}

fn part(text: &LuaString, style: Option<Value>) -> LuaResult<SnapshotSpan> {
    Ok(SnapshotSpan {
        text: text.to_string_lossy(),
        style: match style {
            Some(style) => parse_style(&style)?,
            None => SpanStyle::Named(PART_STYLE.to_owned()),
        },
    })
}

#[cfg(test)]
mod tests {
    use mlua::Lua;
    use test_case::test_case;

    use super::*;

    const ROWS: &str = "{ {key='a', label='a'}, {key='b', label='b'}, {key='c', label='c'} }";

    /// {parse} of the table that {source} is.
    fn read<T>(source: &str, parse: fn(&Table) -> LuaResult<T>) -> LuaResult<T> {
        let lua = Lua::new();
        let table: Table = lua.load(source).eval()?;
        parse(&table)
    }

    fn row(key: &str) -> PickRow {
        read(&format!("{{key='{key}', label='{key}'}}"), parse_row).unwrap()
    }

    fn splice_of(start: u32, end: u32, keys: &[&str]) -> PickPatch {
        PickPatch {
            rows: Some(RowSplice {
                start,
                end,
                rows: keys.iter().map(|key| row(key)).collect(),
            }),
            ..PickPatch::default()
        }
    }

    fn styled(text: &str, style: &str) -> SnapshotSpan {
        SnapshotSpan {
            text: text.into(),
            style: SpanStyle::Named(style.into()),
        }
    }

    #[test]
    fn a_list_is_read_whole() {
        let source = r#"{
            title = "T", footer = { { "Enter", "open" } }, notice = "N", query = "q",
            cursor = { key = "7", nth = 1 }, says_moves = true,
            keys = {
                { key = "<Enter>", after = "pick" },
                { key = "<C-d>", after = "close", confirm = "sure" },
                { key = "<C-r>", prompt = "Name: " },
            },
            rows = { {
                key = 7, nth = 1, label = "a.md", icon = { { "* ", "spinner:accent" } },
                detail = { { "tags", "section", elastic = true }, { "1K" } },
                section = "auth", section_detail = "(2)", depth = 1, locked = "no",
                confirm = { { "<C-d>", "all of it?" } },
            } },
        }"#;
        let id = RowId {
            key: "7".into(),
            nth: 1,
        };
        let key = |key: &str, then| PickKey {
            key: key.into(),
            then,
            confirm: None,
            prompt: None,
        };
        let expected = PickList {
            title: "T".into(),
            footer: vec![("Enter".into(), "open".into())],
            notice: "N".into(),
            query: "q".into(),
            cursor: Some(id.clone()),
            keys: vec![
                key("<CR>", Then::Pick),
                PickKey {
                    confirm: Some("sure".into()),
                    ..key("<C-d>", Then::Close)
                },
                PickKey {
                    prompt: Some("Name: ".into()),
                    ..key("<C-r>", Then::Stay)
                },
            ],
            says_moves: true,
            rows: vec![PickRow {
                id,
                label: "a.md".into(),
                icon: vec![styled("* ", "spinner:accent")],
                detail: vec![styled("tags", "section"), styled("1K", PART_STYLE)],
                elastic: Some(0),
                section: Some("auth".into()),
                section_detail: vec![styled("(2)", PART_STYLE)],
                depth: 1,
                locked: Some("no".into()),
                confirm: vec![("<C-d>".into(), "all of it?".into())],
            }],
        };
        assert_eq!(read(source, parse_list).unwrap(), expected);
    }

    #[test_case("{ rows = { {label='x'} } }" ; "row_without_a_key")]
    #[test_case("{ rows = { {key='x'} } }" ; "row_without_a_label")]
    #[test_case("{ keys = { {key='<nope>'} } }" ; "key_without_a_name")]
    #[test_case("{ keys = { {key='x', after='open'} } }" ; "unknown_after")]
    fn a_broken_list_is_an_error(source: &str) {
        assert!(read(source, parse_list).is_err());
    }

    #[test_case(ROWS, None ; "same_rows")]
    #[test_case("{ {key='a', label='a'}, {key='c', label='c'} }", Some(splice_of(1, 2, &[])) ; "row_gone")]
    #[test_case("{ {key='a', label='a'}, {key='x', label='x'}, {key='c', label='c'} }", Some(splice_of(1, 2, &["x"])) ; "row_replaced")]
    #[test_case("{}", Some(splice_of(0, 3, &[])) ; "all_gone")]
    fn only_the_rows_that_changed_are_sent(rows: &str, expected: Option<PickPatch>) {
        let mut list = read(&format!("{{ rows = {ROWS} }}"), parse_list).unwrap();
        let next = format!("{{ rows = {rows} }}");
        let change = || read(&next, Change::parse).unwrap();

        assert_eq!(change().apply(&mut list), expected);
        assert_eq!(change().apply(&mut list), None, "the list is up to date");
    }

    #[test]
    fn a_change_leaves_out_what_is_as_it_was() {
        let opts = "{ title = 'T', footer = { {'q', 'quit'} }, notice = 'N' }";
        let mut list = read(opts, parse_list).unwrap();
        let change = "{ title = 'T', footer = {}, notice = '', cursor = { key = 'a' } }";
        let patch = read(change, Change::parse).unwrap().apply(&mut list);

        let expected = PickPatch {
            footer: Some(Vec::new()),
            notice: Some(String::new()),
            cursor: Some(row("a").id),
            ..PickPatch::default()
        };
        assert_eq!(patch, Some(expected));
    }
}
