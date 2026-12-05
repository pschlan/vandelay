/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;

pub(super) const SUBJECT: i64 = 1;
pub(super) const FROM: i64 = 2;
pub(super) const TO: i64 = 3;
pub(super) const CC: i64 = 4;
pub(super) const PRIORITY: i64 = 9;

pub(super) const EQUAL: i64 = 1;
pub(super) const NOT_EQUAL: i64 = 2;
pub(super) const CONTAINS: i64 = 3;
pub(super) const NOT_CONTAINS: i64 = 4;
pub(super) const STARTS: i64 = 5;
pub(super) const ENDS: i64 = 6;

pub(super) const MOVE: i64 = 1;
pub(super) const BLOCK: i64 = 2;
pub(super) const DELETE: i64 = 3;
pub(super) const MARK_READ: i64 = 4;
pub(super) const MARK: i64 = 6;
pub(super) const STOP: i64 = 7;
pub(super) const FORWARD: i64 = 10;

pub(super) const AND: i64 = 1;

#[derive(Debug, Clone)]
pub(super) struct Filter {
    pub title: String,
    pub link: i64,
    pub conditions: Vec<Condition>,
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone)]
pub(super) struct Condition {
    pub field: i64,
    pub op: i64,
    pub val: String,
}

#[derive(Debug, Clone)]
pub(super) struct Action {
    pub op: i64,
    pub val: i64,
    pub text: String,
}

pub(super) struct Script {
    pub text: String,
    pub notes: Vec<String>,
}

pub(super) fn compile(
    forward: Option<(&str, bool)>,
    filters: &[Filter],
    folders: &HashMap<i64, String>,
) -> Script {
    let mut notes = Vec::new();
    let mut body = String::new();
    let mut fileinto = false;
    let mut copy = false;
    let mut flags = false;
    let delete_after_forward = forward.is_some_and(|(_, delete)| delete);

    for filter in filters {
        let noted = notes.len();
        match render_filter(filter, folders, delete_after_forward, &mut notes) {
            Some(block) => {
                fileinto |= block.fileinto;
                copy |= block.copy;
                flags |= block.flags;
                body.push_str(&block.text);
                body.push('\n');
            }
            None if notes.len() == noted => notes.push(format!(
                "filter {:?} was not copied; none of its tests or actions map to Sieve",
                filter.title
            )),
            None => {}
        }
    }

    if let Some((address, delete)) = forward {
        if delete {
            let _ = writeln!(body, "redirect {};", quote(address));
            let _ = writeln!(body, "stop;");
        } else {
            copy = true;
            let _ = writeln!(body, "redirect :copy {};", quote(address));
        }
    }

    if body.trim().is_empty() {
        return Script {
            text: String::new(),
            notes,
        };
    }

    let mut require = Vec::new();
    if fileinto {
        require.push("\"fileinto\"");
    }
    if copy {
        require.push("\"copy\"");
    }
    if flags {
        require.push("\"imap4flags\"");
    }
    let mut text = String::new();
    if !require.is_empty() {
        let _ = writeln!(text, "require [{}];", require.join(", "));
        text.push('\n');
    }
    text.push_str(body.trim_end());
    text.push('\n');
    Script { text, notes }
}

struct Block {
    text: String,
    fileinto: bool,
    copy: bool,
    flags: bool,
}

fn render_filter(
    filter: &Filter,
    folders: &HashMap<i64, String>,
    delete_after_forward: bool,
    notes: &mut Vec<String>,
) -> Option<Block> {
    let mut tests = Vec::new();
    let mut dropped_test = false;
    for condition in &filter.conditions {
        match test(condition) {
            Some(test) => tests.push(test),
            None => dropped_test = true,
        }
    }
    if dropped_test {
        notes.push(format!(
            "filter {:?} uses a condition that is not copied",
            filter.title
        ));
    }
    if filter.link == AND && dropped_test {
        notes.push(format!(
            "filter {:?} was not copied because an AND condition could not be represented",
            filter.title
        ));
        return None;
    }
    if tests.is_empty() {
        return None;
    }

    let mut actions = String::new();
    let mut fileinto = false;
    let mut copy = false;
    let mut flags = false;
    let mut emitted = false;
    for action in &filter.actions {
        match action.op {
            MOVE if delete_after_forward => notes.push(format!(
                "filter {:?} moves mail, which is skipped because the account deletes mail after forwarding",
                filter.title
            )),
            MOVE => match folders.get(&action.val) {
                Some(path) => {
                    fileinto = true;
                    emitted = true;
                    let _ = writeln!(actions, "    fileinto {};", quote(path));
                }
                None => notes.push(format!(
                    "filter {:?} moves mail to a folder that is not imported",
                    filter.title
                )),
            },
            BLOCK | DELETE => {
                emitted = true;
                let _ = writeln!(actions, "    discard;");
                let _ = writeln!(actions, "    stop;");
            }
            MARK_READ => {
                flags = true;
                emitted = true;
                let _ = writeln!(actions, "    addflag \"\\\\Seen\";");
            }
            MARK => {
                flags = true;
                emitted = true;
                let _ = writeln!(actions, "    addflag \"\\\\Flagged\";");
            }
            FORWARD => match address(&action.text) {
                Some(addr) => {
                    emitted = true;
                    if delete_after_forward {
                        let _ = writeln!(actions, "    redirect {};", quote(addr));
                        let _ = writeln!(actions, "    stop;");
                    } else {
                        copy = true;
                        let _ = writeln!(actions, "    redirect :copy {};", quote(addr));
                    }
                }
                None => notes.push(format!(
                    "filter {:?} forwards to an address that is not copied",
                    filter.title
                )),
            },
            STOP => {
                emitted = true;
                let _ = writeln!(actions, "    stop;");
            }
            _ => notes.push(format!(
                "filter {:?} has an action that is not copied",
                filter.title
            )),
        }
    }
    if !emitted {
        return None;
    }
    let joiner = if filter.link == AND { "allof" } else { "anyof" };
    let mut text = format!("if {joiner} (\n");
    for (index, test) in tests.iter().enumerate() {
        let comma = if index + 1 == tests.len() { "" } else { "," };
        let _ = writeln!(text, "    {test}{comma}");
    }
    text.push_str(") {\n");
    text.push_str(&actions);
    text.push_str("}\n");
    Some(Block {
        text,
        fileinto,
        copy,
        flags,
    })
}

fn test(condition: &Condition) -> Option<String> {
    let header = match condition.field {
        SUBJECT => "Subject",
        FROM => "From",
        TO => "To",
        CC => "Cc",
        PRIORITY => "X-Priority",
        _ => return None,
    };
    if condition.field == PRIORITY {
        let token = match condition.val.as_str() {
            "high" => "1",
            "low" => "5",
            "normal" => "3",
            _ => return None,
        };
        return Some(format!("header :contains {header:?} {token:?}"));
    }
    let value = condition.val.as_str();
    let test = match condition.op {
        EQUAL if matches!(condition.field, FROM | TO | CC) && value.contains('@') => {
            format!(
                "anyof (header :is {header:?} {}, address :is {header:?} {})",
                quote(value),
                quote(value)
            )
        }
        EQUAL => format!("header :is {header:?} {}", quote(value)),
        NOT_EQUAL => format!("not header :is {header:?} {}", quote(value)),
        CONTAINS => format!("header :contains {header:?} {}", quote(value)),
        NOT_CONTAINS => format!("not header :contains {header:?} {}", quote(value)),
        STARTS => format!(
            "header :matches {header:?} {}",
            quote_match(value, false, true)
        ),
        ENDS => format!(
            "header :matches {header:?} {}",
            quote_match(value, true, false)
        ),
        _ => return None,
    };
    Some(test)
}

fn quote(value: &str) -> String {
    quote_match(value, false, false)
}

fn quote_match(value: &str, leading_wild: bool, trailing_wild: bool) -> String {
    let mut out = String::from("\"");
    if leading_wild {
        out.push('*');
    }
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '*' | '?' if leading_wild || trailing_wild => {
                out.push('\\');
                out.push(ch);
            }
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    if trailing_wild {
        out.push('*');
    }
    out.push('"');
    out
}

pub(super) fn address(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if let Some(start) = trimmed.rfind('<')
        && let Some(end) = trimmed[start + 1..].find('>')
    {
        let inner = trimmed[start + 1..start + 1 + end].trim();
        if inner.contains('@') && !inner.contains(char::is_whitespace) {
            return Some(inner);
        }
    }
    if trimmed.contains('@') && !trimmed.contains(char::is_whitespace) {
        return Some(trimmed);
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{AND, Action, CONTAINS, Condition, FROM, Filter, MOVE, SUBJECT, compile};

    #[test]
    fn subject_move_becomes_fileinto() {
        let mut folders = HashMap::new();
        folders.insert(9, "News".to_owned());
        let filter = Filter {
            title: "news".to_owned(),
            link: AND,
            conditions: vec![Condition {
                field: SUBJECT,
                op: CONTAINS,
                val: "newsletter".to_owned(),
            }],
            actions: vec![Action {
                op: MOVE,
                val: 9,
                text: String::new(),
            }],
        };
        let script = compile(None, &[filter], &folders);
        assert!(script.text.contains("require [\"fileinto\"];"));
        assert!(
            script
                .text
                .contains("header :contains \"Subject\" \"newsletter\"")
        );
        assert!(script.text.contains("fileinto \"News\";"));
        assert!(script.notes.is_empty());
    }

    #[test]
    fn unsupported_and_condition_drops_the_rule() {
        let filter = Filter {
            title: "sms".to_owned(),
            link: AND,
            conditions: vec![
                Condition {
                    field: FROM,
                    op: CONTAINS,
                    val: "boss@example.test".to_owned(),
                },
                Condition {
                    field: 15,
                    op: 1,
                    val: "yes".to_owned(),
                },
            ],
            actions: vec![Action {
                op: MOVE,
                val: 0,
                text: String::new(),
            }],
        };
        let mut folders = HashMap::new();
        folders.insert(0, "INBOX".to_owned());
        let script = compile(None, &[filter], &folders);
        assert!(script.text.is_empty());
        assert!(!script.notes.is_empty());
    }

    #[test]
    fn account_forward_keeps_a_copy_unless_delete_is_set() {
        let kept = compile(Some(("a@example.test", false)), &[], &HashMap::new());
        assert!(kept.text.contains("require [\"copy\"];"));
        assert!(kept.text.contains("redirect :copy \"a@example.test\";"));
        let deleted = compile(Some(("a@example.test", true)), &[], &HashMap::new());
        assert!(deleted.text.contains("redirect \"a@example.test\";"));
        assert!(!deleted.text.contains(":copy"));
    }
}
