/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::sync::keywords::{Keywords, SystemKeyword};

const UNREAD: i64 = 1;
const ANSWERED: i64 = 2;
const FORWARDED: i64 = 4;
const DELETED: i64 = 8;
const FLAGGED: i64 = 16;
const DRAFT: i64 = 1024;

pub(super) fn keywords(flags: i64) -> String {
    let mut keywords = Keywords::with_capacity(6);
    if flags & UNREAD == 0 {
        keywords.push_system(SystemKeyword::Seen);
    }
    if flags & ANSWERED != 0 {
        keywords.push_system(SystemKeyword::Answered);
    }
    if flags & FORWARDED != 0 {
        keywords.push_system(SystemKeyword::Forwarded);
    }
    if flags & DELETED != 0 {
        keywords.push_system(SystemKeyword::Deleted);
    }
    if flags & FLAGGED != 0 {
        keywords.push_system(SystemKeyword::Flagged);
    }
    if flags & DRAFT != 0 {
        keywords.push_system(SystemKeyword::Draft);
    }
    keywords.sort();
    keywords.to_json()
}

#[cfg(test)]
mod tests {
    use super::keywords;

    #[test]
    fn unread_bit_hides_seen_and_recent_bit_is_ignored() {
        assert_eq!(keywords(0), r#"["$seen"]"#);
        assert_eq!(keywords(1), "[]");
        assert_eq!(keywords(32), r#"["$seen"]"#);
        assert_eq!(
            keywords(1 | 2 | 4 | 8 | 16 | 1024),
            r#"["$answered","$deleted","$draft","$flagged","$forwarded"]"#
        );
    }
}
