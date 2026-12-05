/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use time::OffsetDateTime;

#[derive(Debug, Clone)]
pub(super) struct Contact {
    pub id: i64,
    pub first: String,
    pub last: String,
    pub salutation: String,
    pub company: String,
    pub position: String,
    pub street: String,
    pub zip: String,
    pub city: String,
    pub country: String,
    pub tel: String,
    pub fax: String,
    pub mobile: String,
    pub email: String,
    pub work_street: String,
    pub work_zip: String,
    pub work_city: String,
    pub work_country: String,
    pub work_tel: String,
    pub work_fax: String,
    pub work_mobile: String,
    pub work_email: String,
    pub web: String,
    pub comment: String,
    pub birthday: i64,
    pub uid: String,
    pub picture: Vec<u8>,
    pub groups: Vec<String>,
}

pub(super) fn render(contact: &Contact, owner: i64) -> String {
    let mut lines = vec!["BEGIN:VCARD".to_owned(), "VERSION:3.0".to_owned()];
    let uid = if contact.uid.trim().is_empty() {
        format!("b1gmail-{owner}-{}", contact.id)
    } else {
        contact.uid.trim().to_owned()
    };
    lines.push(format!("UID:{}", escape(&uid)));
    let honorific = match contact.salutation.as_str() {
        "herr" => "Mr.",
        "frau" => "Ms.",
        _ => "",
    };
    lines.push(format!(
        "N:{};{};;{};",
        escape(&contact.last),
        escape(&contact.first),
        escape(honorific)
    ));
    let display = format!("{} {}", contact.first.trim(), contact.last.trim());
    let display = display.trim();
    let fn_value = if !display.is_empty() {
        display.to_owned()
    } else if !contact.company.trim().is_empty() {
        contact.company.trim().to_owned()
    } else if !contact.email.trim().is_empty() {
        contact.email.trim().to_owned()
    } else {
        "Contact".to_owned()
    };
    lines.push(format!("FN:{}", escape(&fn_value)));
    push_text(&mut lines, "ORG", &contact.company);
    push_text(&mut lines, "TITLE", &contact.position);
    push_adr(
        &mut lines,
        "HOME",
        &contact.street,
        &contact.city,
        &contact.zip,
        &contact.country,
    );
    push_adr(
        &mut lines,
        "WORK",
        &contact.work_street,
        &contact.work_city,
        &contact.work_zip,
        &contact.work_country,
    );
    push_tel(&mut lines, "HOME", &contact.tel);
    push_tel(&mut lines, "HOME,FAX", &contact.fax);
    push_tel(&mut lines, "HOME,CELL", &contact.mobile);
    push_tel(&mut lines, "WORK", &contact.work_tel);
    push_tel(&mut lines, "WORK,FAX", &contact.work_fax);
    push_tel(&mut lines, "WORK,CELL", &contact.work_mobile);
    push_email(&mut lines, "HOME", &contact.email);
    push_email(&mut lines, "WORK", &contact.work_email);
    push_text(&mut lines, "URL", &contact.web);
    push_text(&mut lines, "NOTE", &contact.comment);
    if contact.birthday > 0
        && let Ok(when) = OffsetDateTime::from_unix_timestamp(contact.birthday)
    {
        lines.push(format!(
            "BDAY:{:04}-{:02}-{:02}",
            when.year(),
            u8::from(when.month()),
            when.day()
        ));
    }
    if !contact.groups.is_empty() {
        let categories = contact
            .groups
            .iter()
            .map(|group| escape(group))
            .collect::<Vec<_>>()
            .join(",");
        lines.push(format!("CATEGORIES:{categories}"));
    }
    if let Some(kind) = photo_type(&contact.picture) {
        lines.push(format!(
            "PHOTO;ENCODING=b;TYPE={kind}:{}",
            base64(&contact.picture)
        ));
    }
    lines.push("END:VCARD".to_owned());
    lines.join("\r\n") + "\r\n"
}

fn push_text(lines: &mut Vec<String>, name: &str, value: &str) {
    if !value.trim().is_empty() {
        lines.push(format!("{name}:{}", escape(value.trim())));
    }
}

fn push_tel(lines: &mut Vec<String>, kind: &str, value: &str) {
    if !value.trim().is_empty() {
        lines.push(format!("TEL;TYPE={kind}:{}", escape(value.trim())));
    }
}

fn push_email(lines: &mut Vec<String>, kind: &str, value: &str) {
    if !value.trim().is_empty() {
        lines.push(format!(
            "EMAIL;TYPE=INTERNET;TYPE={kind}:{}",
            escape(value.trim())
        ));
    }
}

fn push_adr(
    lines: &mut Vec<String>,
    kind: &str,
    street: &str,
    city: &str,
    zip: &str,
    country: &str,
) {
    if [street, city, zip, country]
        .iter()
        .all(|part| part.trim().is_empty())
    {
        return;
    }
    lines.push(format!(
        "ADR;TYPE={kind}:;;{};{};;{};{}",
        escape(street.trim()),
        escape(city.trim()),
        escape(zip.trim()),
        escape(country.trim())
    ));
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' | ';' | ',' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => {}
            ch => out.push(ch),
        }
    }
    out
}

fn photo_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("JPEG")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("GIF")
    } else {
        None
    }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let n = u32::from_be_bytes([0, bytes[index], bytes[index + 1], bytes[index + 2]]);
        for shift in [18, 12, 6, 0] {
            out.push(TABLE[((n >> shift) & 0x3F) as usize] as char);
        }
        index += 3;
    }
    let rest = bytes.len() - index;
    if rest == 1 {
        let n = u32::from(bytes[index]) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push_str("==");
    } else if rest == 2 {
        let n = (u32::from(bytes[index]) << 16) | (u32::from(bytes[index + 1]) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Contact, render};

    fn sample() -> Contact {
        Contact {
            id: 4,
            first: "Ada".to_owned(),
            last: "Lovelace".to_owned(),
            salutation: "frau".to_owned(),
            company: "Analytical".to_owned(),
            position: String::new(),
            street: "1 Engine".to_owned(),
            zip: "1".to_owned(),
            city: "London".to_owned(),
            country: "UK".to_owned(),
            tel: String::new(),
            fax: String::new(),
            mobile: String::new(),
            email: "ada@example.test".to_owned(),
            work_street: String::new(),
            work_zip: String::new(),
            work_city: String::new(),
            work_country: String::new(),
            work_tel: String::new(),
            work_fax: String::new(),
            work_mobile: String::new(),
            work_email: String::new(),
            web: String::new(),
            comment: String::new(),
            birthday: 0,
            uid: String::new(),
            picture: Vec::new(),
            groups: vec!["Friends".to_owned()],
        }
    }

    #[test]
    fn card_has_uid_name_and_category() {
        let text = render(&sample(), 3);
        assert!(text.contains("UID:b1gmail-3-4"));
        assert!(text.contains("FN:Ada Lovelace"));
        assert!(text.contains("N:Lovelace;Ada;;Ms.;"));
        assert!(text.contains("CATEGORIES:Friends"));
        assert!(text.contains("EMAIL;TYPE=INTERNET;TYPE=HOME:ada@example.test"));
    }
}
