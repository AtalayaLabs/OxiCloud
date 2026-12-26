//! Applies a REST contact edit to the stored vCard.
//!
//! The stored body is authoritative: only the properties whose fields differ
//! between `before` and `after` are rewritten, every other line keeps its
//! bytes. Rendering from the structured fields instead dropped PHOTO, X-*,
//! CATEGORIES, `itemN.` groups and so on.

use super::contact_service::ContactService;
use crate::application::adapters::param_encoding::{encode_param_value, render_param_value};
use crate::domain::entities::contact::Contact;

/// Properties a card may repeat. A line whose value is not the one in the
/// structured field was never shown to the user, so an edit must not replace it.
const REPEATABLE: [&str; 4] = ["NICKNAME", "ORG", "TITLE", "NOTE"];

/// Parameters that describe the old value and are wrong for a new one.
const VALUE_BOUND_PARAMS: [&str; 7] = [
    "VALUE",
    "ENCODING",
    "CHARSET",
    "SORT-AS",
    "LABEL",
    "GEO",
    "X-APPLE-OMIT-YEAR",
];

pub(super) fn merge_vcard(stored: &str, before: &Contact, after: &Contact) -> String {
    let mut card = Card::new(stored);

    if !same_text(
        before.full_name().unwrap_or_default(),
        after.full_name().unwrap_or_default(),
    ) || card.first("FN").is_none()
    {
        // FN is mandatory, so clearing it falls back to the name parts.
        let parts = format!(
            "{} {}",
            after.first_name().unwrap_or_default(),
            after.last_name().unwrap_or_default()
        );
        let name = [after.full_name().unwrap_or_default(), &parts, "Unknown"]
            .into_iter()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        card.set_text("FN", before.full_name(), Some(name));
    }
    card.set_name(before, after);
    card.set_text("NICKNAME", before.nickname(), after.nickname());
    for name in ["EMAIL", "TEL", "ADR"] {
        card.set_list(name, &entries(before, name), &entries(after, name));
    }
    card.set_text("ORG", before.organization(), after.organization());
    card.set_text("TITLE", before.title(), after.title());
    card.set_text("NOTE", before.notes(), after.notes());

    let date = |d: Option<&chrono::NaiveDate>| d.map(|d| d.format("%Y%m%d").to_string());
    card.set_text(
        "BDAY",
        date(before.birthday()).as_deref(),
        date(after.birthday()).as_deref(),
    );
    let anniversary = if card.first("X-ANNIVERSARY").is_some() {
        "X-ANNIVERSARY"
    } else {
        "ANNIVERSARY"
    };
    card.set_text(
        anniversary,
        date(before.anniversary()).as_deref(),
        date(after.anniversary()).as_deref(),
    );
    card.set_text("PHOTO", before.photo_url(), after.photo_url());

    if card.lines.concat() != stored
        && let Some(i) = card.first("REV")
    {
        let rev = after.updated_at().format("%Y%m%dT%H%M%SZ").to_string();
        card.edit(i, |p| p.set_value(rev));
    }
    card.lines.concat()
}

/// One EMAIL, TEL or ADR entry as the structured fields hold it.
struct Entry {
    kind: String,
    values: Vec<String>,
}

impl Entry {
    fn same_values(&self, other: &Entry) -> bool {
        self.values.len() == other.values.len()
            && self
                .values
                .iter()
                .zip(&other.values)
                .all(|(a, b)| same_text(a, b))
    }

    fn same(&self, other: &Entry) -> bool {
        self.kind.eq_ignore_ascii_case(&other.kind) && self.same_values(other)
    }
}

fn entries(contact: &Contact, name: &str) -> Vec<Entry> {
    let entry = |kind: &str, values: Vec<String>| Entry {
        kind: kind.to_string(),
        values,
    };
    match name {
        "EMAIL" => contact
            .email()
            .iter()
            .map(|e| entry(&e.r#type, vec![e.email.clone()]))
            .collect(),
        "TEL" => contact
            .phone()
            .iter()
            .map(|p| entry(&p.r#type, vec![p.number.clone()]))
            .collect(),
        _ => contact
            .address()
            .iter()
            .map(|a| {
                let parts = [&a.street, &a.city, &a.state, &a.postal_code, &a.country];
                entry(
                    &a.r#type,
                    parts.map(|p| p.clone().unwrap_or_default()).to_vec(),
                )
            })
            .collect(),
    }
}

fn same_text(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

/// Keeps a value on one content line. Commas and backslashes stay as they are:
/// the fields hold vCard-encoded text after a CardDAV PUT, so escaping them
/// again would double the escapes.
fn one_line(value: &str) -> String {
    value.replace("\r\n", "\n").replace(['\n', '\r'], "\\n")
}

/// `one_line` for one component of N / ADR, where a bare `;` is a separator
/// and a backslash at the end would escape the next one.
fn component(value: &str) -> String {
    let mut text = split_components(&one_line(value)).join("\\;");
    if ends_escaping(&text) {
        text.push('\\');
    }
    text
}

/// Whether the text ends in a backslash that escapes whatever follows.
fn ends_escaping(text: &str) -> bool {
    text.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

/// Splits at every `;` that is not escaped.
fn split_components(value: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut escaped = false;
    for c in value.chars() {
        if c == ';' && !escaped {
            parts.push(String::new());
        } else if let Some(last) = parts.last_mut() {
            last.push(c);
        }
        escaped = c == '\\' && !escaped;
    }
    parts
}

/// Splits at every `sep` outside double quotes.
fn split_unquoted(text: &str, sep: char) -> Vec<&str> {
    let mut quoted = false;
    text.split(|c| {
        quoted ^= c == '"';
        c == sep && !quoted
    })
    .collect()
}

fn type_token(name: &str, kind: &str) -> String {
    if name == "TEL" {
        return match kind {
            "mobile" => "CELL",
            "home" => "HOME",
            "work" => "WORK",
            "fax" => "FAX",
            _ => "OTHER",
        }
        .to_string();
    }
    let mut token = String::new();
    crate::common::fmt::push_upper(&mut token, kind);
    token
}

/// An unfolded content line: `[group.]NAME[;param…]:value`.
struct Property {
    group: Option<String>,
    name: String,
    params: Vec<String>,
    value: String,
}

impl Property {
    fn new(name: &str) -> Self {
        Self {
            group: None,
            name: name.to_string(),
            params: Vec::new(),
            value: String::new(),
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        let line = raw
            .replace("\r\n", "\n")
            .replace("\n ", "")
            .replace("\n\t", "");
        let line = line.trim_end_matches('\n');
        let head = split_unquoted(line, ':')[0];
        let value = line.get(head.len() + 1..)?;
        let mut params = split_unquoted(head, ';').into_iter();
        let name = params.next()?;
        let (group, name) = match name.split_once('.') {
            Some((group, name)) => (Some(group.to_string()), name),
            None => (None, name),
        };
        Some(Self {
            group,
            name: name.to_string(),
            params: params.map(str::to_string).collect(),
            value: value.to_string(),
        })
    }

    fn render(&self, eol: &str) -> String {
        let mut line = String::new();
        if let Some(group) = &self.group {
            line.push_str(group);
            line.push('.');
        }
        line.push_str(&self.name);
        for param in &self.params {
            line.push(';');
            line.push_str(param);
        }
        line.push(':');
        line.push_str(&self.value);
        line.push_str(eol);
        line
    }

    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    fn set_value(&mut self, value: String) {
        self.value = value;
        self.params.retain(|p| {
            let key = p.split('=').next().unwrap_or_default();
            !VALUE_BOUND_PARAMS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(key))
        });
        if self.is("PHOTO") {
            // An inline image's TYPE does not describe the linked one.
            self.params = vec!["VALUE=URI".to_string()];
        }
    }

    /// Writes the changed components, starting at `offset`, and keeps the rest
    /// (middle names, prefixes, post office box, …).
    fn set_components(&mut self, offset: usize, old: &[String], new: &[String]) {
        let shows_old = |parts: &[String]| {
            old.iter()
                .enumerate()
                .all(|(i, o)| same_text(o, parts.get(offset + i).map_or("", |part| part.as_str())))
        };
        // `parse_vcard` splits at escaped semicolons too. Fields read that way
        // are fragments, and have to go back where they came from.
        let fragments: Vec<String> = self.value.split(';').map(str::to_string).collect();
        let fragmented = !old.is_empty() && shows_old(&fragments);
        let mut parts = if fragmented {
            fragments
        } else {
            split_components(&self.value)
        };
        if parts.len() < offset + new.len() {
            parts.resize(offset + new.len(), String::new());
        }
        for (i, value) in new.iter().enumerate() {
            if !old.get(i).is_some_and(|o| same_text(o, value)) {
                let mut text = component(value);
                if fragmented && ends_escaping(value) && ends_escaping(&parts[offset + i]) {
                    // The backslash still escapes the `;` that split the field.
                    text.pop();
                }
                parts[offset + i] = text;
            }
        }
        self.set_value(parts.join(";"));
    }

    fn set_values(&mut self, old: &[String], new: &[String]) {
        if self.is("ADR") {
            self.set_components(2, old, new);
        } else {
            self.set_value(one_line(&new[0]));
        }
    }

    /// Swaps the one TYPE token that carries the kind, keeping PREF, VOICE, ….
    fn set_kind(&mut self, old: &str, new: &str) {
        let tel = self.is("TEL");
        let name = if tel { "TEL" } else { "" };
        let old_token = type_token(name, old);
        let candidates: Vec<&str> = match old_token.as_str() {
            "CELL" if tel => vec!["CELL", "MOBILE"],
            "OTHER" => vec!["OTHER", "HOME", "WORK", "CELL", "MOBILE", "FAX"],
            token => vec![token],
        };
        let token = type_token(name, new);
        for param in &mut self.params {
            let Some((key, list)) = param.split_once('=') else {
                continue;
            };
            if !key.eq_ignore_ascii_case("TYPE") {
                continue;
            }
            // TYPE="voice,home" quotes the whole list, so its tokens stay bare.
            let inner = list
                .strip_prefix('"')
                .and_then(|l| l.strip_suffix('"'))
                .filter(|l| !l.contains('"'));
            let mut tokens: Vec<String> = split_unquoted(inner.unwrap_or(list), ',')
                .into_iter()
                .map(str::to_string)
                .collect();
            let Some(slot) = tokens
                .iter_mut()
                .find(|t| candidates.iter().any(|c| c.eq_ignore_ascii_case(t)))
            else {
                continue;
            };
            *slot = match inner {
                Some(_) => encode_param_value(&token),
                None => render_param_value(&token),
            };
            let quote = if inner.is_some() { "\"" } else { "" };
            *param = format!("{key}={quote}{}{quote}", tokens.join(","));
            return;
        }
        self.params
            .push(format!("TYPE={}", render_param_value(&token)));
    }
}

/// The body as content lines, each with its folds and line ending. A removed
/// line becomes an empty string so indices stay valid.
struct Card {
    lines: Vec<String>,
    eol: &'static str,
}

impl Card {
    fn new(body: &str) -> Self {
        let mut lines: Vec<String> = Vec::new();
        for line in body.split_inclusive('\n') {
            match lines.last_mut() {
                Some(last) if line.starts_with([' ', '\t']) => last.push_str(line),
                _ => lines.push(line.to_string()),
            }
        }
        let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };
        Self { lines, eol }
    }

    /// Indices and parsed forms of every line with this property name.
    fn all(&self, name: &str) -> Vec<(usize, Property)> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(i, raw)| Some((i, Property::parse(raw)?)))
            .filter(|(_, p)| p.is(name))
            .collect()
    }

    fn first(&self, name: &str) -> Option<usize> {
        self.all(name).first().map(|(i, _)| *i)
    }

    fn edit(&mut self, index: usize, change: impl FnOnce(&mut Property)) {
        if let Some(mut property) = Property::parse(&self.lines[index]) {
            change(&mut property);
            self.lines[index] = property.render(self.eol);
        }
    }

    /// Repeatable properties go in front of their siblings, because clients
    /// that show only one take the first.
    fn add(&mut self, property: &Property) {
        let sibling = REPEATABLE
            .contains(&property.name.as_str())
            .then(|| self.first(&property.name))
            .flatten();
        let end = || {
            self.lines
                .iter()
                .position(|l| l.trim().eq_ignore_ascii_case("END:VCARD"))
        };
        let index = sibling.or_else(end).unwrap_or(self.lines.len());
        self.lines.insert(index, property.render(self.eol));
    }

    /// Removes a line, and Apple's label lines when nothing else in the
    /// `itemN.` group is left for them to describe.
    fn remove(&mut self, index: usize) {
        let group = Property::parse(&self.lines[index]).and_then(|p| p.group);
        self.lines[index].clear();
        let Some(group) = group else { return };
        let members: Vec<(usize, Property)> = self
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, raw)| Some((i, Property::parse(raw)?)))
            .filter(|(_, p)| {
                p.group
                    .as_ref()
                    .is_some_and(|g| g.eq_ignore_ascii_case(&group))
            })
            .collect();
        if members
            .iter()
            .all(|(_, p)| p.is("X-ABLabel") || p.is("X-ABADR"))
        {
            for (i, _) in members {
                self.lines[i].clear();
            }
        }
    }

    fn set_text(&mut self, name: &str, old: Option<&str>, new: Option<&str>) {
        // Cards rendered by older versions lack some fields that are set. A property
        // that a CardDAV client deleted is empty in the fields, too.
        let old = old.filter(|_| self.first(name).is_some());
        let (old, new) = (old.unwrap_or_default(), new.unwrap_or_default());
        if same_text(old, new) {
            return;
        }
        let old_value = one_line(old);
        let lines = self.all(name);
        let shown = lines.iter().find(|(i, p)| {
            // `parse_vcard` reads a folded value up to its first fold only.
            let first_row = self.lines[*i].lines().next().and_then(Property::parse);
            same_text(&p.value, &old_value)
                || first_row.is_some_and(|r| same_text(&r.value, &old_value))
        });
        let index = match shown {
            None if REPEATABLE.contains(&name) => None,
            line => line.or(lines.first()).map(|(i, _)| *i),
        };
        match (index, new.trim().is_empty()) {
            (Some(i), true) => self.remove(i),
            (Some(i), false) => self.edit(i, |p| p.set_value(one_line(new))),
            (None, true) => {}
            (None, false) => {
                let mut property = Property::new(name);
                property.set_value(one_line(new));
                self.add(&property);
            }
        }
    }

    fn set_name(&mut self, before: &Contact, after: &Contact) {
        let parts = |c: &Contact| {
            [c.last_name(), c.first_name()].map(|p| p.unwrap_or_default().to_string())
        };
        let (old, new) = (parts(before), parts(after));
        if old.iter().zip(&new).all(|(a, b)| same_text(a, b)) {
            return;
        }
        match self.first("N") {
            Some(i) => self.edit(i, |p| p.set_components(0, &old, &new)),
            None => {
                let mut property = Property::new("N");
                property.value = ";;;;".to_string();
                property.set_components(0, &[], &new);
                self.add(&property);
            }
        }
    }

    fn set_list(&mut self, name: &str, old: &[Entry], new: &[Entry]) {
        // Which line does each old entry come from?
        let mut lines = self.all(name);
        let mut line_of: Vec<Option<usize>> = vec![None; old.len()];
        for with_kind in [true, false] {
            for (entry, slot) in old.iter().zip(&mut line_of) {
                if slot.is_none()
                    && let Some(at) = lines
                        .iter()
                        .position(|(i, p)| shows(&self.lines[*i], p, name, entry, with_kind))
                {
                    *slot = Some(lines.remove(at).0);
                }
            }
        }

        // Pair new entries with old ones: unchanged, then same value with
        // another kind, then edited in place at the same position.
        let mut kept = vec![false; old.len()];
        let mut done = vec![false; new.len()];
        for pass in 0..3 {
            for (j, entry) in new.iter().enumerate() {
                if done[j] {
                    continue;
                }
                let Some(i) = (0..old.len()).find(|&i| {
                    !kept[i]
                        && match pass {
                            0 => old[i].same(entry),
                            1 => old[i].same_values(entry),
                            // Shorter lists shift positions, so they prove nothing.
                            _ => i == j && new.len() >= old.len(),
                        }
                }) else {
                    continue;
                };
                kept[i] = true;
                if pass > 0 {
                    // The card has no line for the old entry: add one below.
                    let Some(line) = line_of[i] else { continue };
                    self.edit(line, |p| {
                        if !old[i].same_values(entry) {
                            p.set_values(&old[i].values, &entry.values);
                        }
                        if !old[i].kind.eq_ignore_ascii_case(&entry.kind) {
                            p.set_kind(&old[i].kind, &entry.kind);
                        }
                    });
                }
                done[j] = true;
            }
        }
        for (i, line) in line_of.into_iter().enumerate() {
            if let (false, Some(line)) = (kept[i], line) {
                self.remove(line);
            }
        }
        for (entry, _) in new.iter().zip(done).filter(|(_, done)| !done) {
            let mut property = Property::new(name);
            let kind = type_token(name, &entry.kind);
            property
                .params
                .push(format!("TYPE={}", render_param_value(&kind)));
            if name == "ADR" {
                property.value = ";;;;;;".to_string();
            }
            property.set_values(&[], &entry.values);
            self.add(&property);
        }
    }
}

/// Whether the structured entry was read from, or written to, this line.
fn shows(raw: &str, property: &Property, name: &str, entry: &Entry, with_kind: bool) -> bool {
    // As parsed at PUT time (no groups, first fold only, `tel:` stripped).
    let ungrouped = match &property.group {
        Some(_) => raw.split_once('.').map_or(raw, |(_, rest)| rest),
        None => raw,
    };
    let parsed = ContactService::parse_vcard(ungrouped)
        .map(|c| entries(&c, name))
        .unwrap_or_default();
    if parsed
        .iter()
        .any(|p| p.same_values(entry) && (!with_kind || p.kind.eq_ignore_ascii_case(&entry.kind)))
    {
        return true;
    }
    if with_kind {
        return false;
    }
    // As written by an earlier edit, with escapes the parser does not undo.
    if name != "ADR" {
        return same_text(&property.value, &one_line(&entry.values[0]));
    }
    let written = split_components(&property.value);
    written.len() == 2 + entry.values.len()
        && written[2..]
            .iter()
            .zip(&entry.values)
            .all(|(w, v)| same_text(w, &component(v)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::contact::Phone;

    const RICH: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Client//EN\r\nUID:rich-1\r\n\
        FN:Max Beispiel\r\nN:Beispiel;Max;Karl;Dr.;jun.\r\nBDAY;VALUE=date:1980-02-29\r\n\
        CATEGORIES:Freunde,Verein\r\nIMPP;X-SERVICE-TYPE=Signal:signal:+491\r\n\
        TEL;TYPE=cell,pref;VALUE=uri:tel:+15551234567\r\nTEL;TYPE=Work:+1555\r\n\
        EMAIL;TYPE=INTERNET;PREF=1:max@example.org\r\n\
        item1.URL:https://example.org\r\nitem1.X-ABLabel:Blog\r\n\
        ADR;TYPE=HOME:PF 12;;Weg 1;Bern;BE;3000;Schweiz\r\n\
        PHOTO;ENCODING=b;TYPE=JPEG:AAAA\r\n BBBB\r\n CCCC\r\nX-CUSTOM;X-P=\"a:b\":bleibt\r\n\
        END:VCARD\r\n";

    /// Applies an edit the way `update_contact` does: the "before" fields come
    /// from the parser that read the client's PUT.
    fn edit(stored: &str, change: impl FnOnce(&mut Contact)) -> String {
        let before = ContactService::parse_vcard(stored).expect("valid vcard");
        let mut after = before.clone();
        change(&mut after);
        after.set_updated_at(chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("valid"));
        ContactService::edited_vcard(&before, &after)
    }

    fn with_phones(c: &mut Contact, change: impl FnOnce(&mut Vec<Phone>)) {
        let mut phones = c.phone().to_vec();
        change(&mut phones);
        c.set_phone(phones);
    }

    fn phone(number: &str, kind: &str) -> Phone {
        Phone {
            number: number.to_string(),
            r#type: kind.to_string(),
            is_primary: false,
        }
    }

    // Regression pin: a phone edit in the web UI replaced the client's
    // whole vCard with the few properties REST models, photo included.
    #[test]
    fn a_phone_edit_changes_only_that_line() {
        let merged = edit(RICH, |c| {
            with_phones(c, |p| p[0].number = "+15559999999".to_string())
        });
        assert_eq!(
            merged,
            RICH.replace(
                "TEL;TYPE=cell,pref;VALUE=uri:tel:+15551234567",
                "TEL;TYPE=cell,pref:+15559999999"
            )
        );
    }

    // The old renderer left these out of the card of a REST contact, and only
    // changed fields were written, so CardDAV clients never got to see them.
    #[test]
    fn an_edit_adds_fields_that_the_stored_card_lacks() {
        let mut before = ContactService::parse_vcard(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:rest-1\r\nFN:Max\r\nN:;Max;;;\r\nEND:VCARD\r\n",
        )
        .expect("valid vcard");
        before.set_nickname(Some("Maxi".to_string()));
        before.set_photo_url(Some("https://example.org/a.jpg".to_string()));
        before.set_anniversary(chrono::NaiveDate::from_ymd_opt(2010, 6, 1));
        let mut after = before.clone();
        after.set_title(Some("Boss".to_string()));
        let merged = ContactService::edited_vcard(&before, &after);
        for line in [
            "NICKNAME:Maxi",
            "PHOTO;VALUE=URI:https://example.org/a.jpg",
            "ANNIVERSARY:20100601",
            "TITLE:Boss",
        ] {
            assert_eq!(merged.matches(line).count(), 1, "{line} in {merged}");
        }
        after.set_vcard(merged.clone());
        assert_eq!(ContactService::edited_vcard(&after, &after), merged);
    }

    #[test]
    fn an_edit_without_changes_keeps_every_byte() {
        assert_eq!(edit(RICH, |_| {}), RICH);
        // The editor trims, which is no change either.
        let spaced = RICH.replace("FN:Max", "FN: Max");
        let same = edit(&spaced, |c| {
            c.set_full_name(Some("Max Beispiel".to_string()))
        });
        assert_eq!(same, spaced);
    }

    #[test]
    fn a_new_type_keeps_the_other_type_tokens() {
        let merged = edit(RICH, |c| {
            with_phones(c, |p| p[0].r#type = "home".to_string());
            let mut email = c.email().to_vec();
            email[0].r#type = "work".to_string();
            c.set_email(email);
        });
        assert_eq!(
            merged,
            RICH.replace("TYPE=cell,pref", "TYPE=HOME,pref")
                .replace("TYPE=INTERNET;PREF=1", "TYPE=INTERNET;PREF=1;TYPE=WORK")
        );
        // vCard 4.0 may quote the whole list.
        let v4 = "BEGIN:VCARD\nVERSION:4.0\nFN:A\nTEL;TYPE=\"voice,home\";PREF=1:+1\nEND:VCARD\n";
        assert_eq!(
            edit(v4, |c| with_phones(c, |p| p[0].r#type = "work".to_string())),
            v4.replace("voice,home", "voice,WORK")
        );
    }

    #[test]
    fn list_entries_are_removed_and_added_one_by_one() {
        let merged = edit(RICH, |c| {
            with_phones(c, |p| drop(p.remove(0)));
        });
        assert_eq!(
            merged,
            RICH.replace("TEL;TYPE=cell,pref;VALUE=uri:tel:+15551234567\r\n", "")
        );
        let merged = edit(RICH, |c| with_phones(c, |p| p.push(phone("+41", "fax"))));
        assert_eq!(
            merged,
            RICH.replace("END:VCARD", "TEL;TYPE=FAX:+41\r\nEND:VCARD")
        );
    }

    // A later edit has to find the line an earlier one wrote, escapes included.
    #[test]
    fn a_line_written_by_an_edit_is_found_again() {
        let mut address = ContactService::parse_vcard(RICH).expect("valid").address()[0].clone();
        address.street = Some("Weg 1; Hof".to_string());
        let mut contact = Contact::default();
        contact.push_address(address);
        let body = ContactService::generate_vcard(&contact);
        assert!(body.contains("ADR;TYPE=HOME:;;Weg 1\\; Hof;Bern;BE;3000;Schweiz\r\n"));
        contact.set_vcard(body);
        let emptied = ContactService::edited_vcard(&contact, &Contact::default());
        assert!(!emptied.contains("ADR"), "{emptied}");
    }

    #[test]
    fn unmodelled_components_survive_name_and_address_edits() {
        let merged = edit(RICH, |c| {
            c.set_first_name(Some("Moritz".to_string()));
            let mut address = c.address().to_vec();
            address[0].city = Some("Thun".to_string());
            c.set_address(address);
        });
        assert_eq!(
            merged,
            RICH.replace("N:Beispiel;Max;Karl", "N:Beispiel;Moritz;Karl")
                .replace("Weg 1;Bern", "Weg 1;Thun")
        );
    }

    // `parse_vcard` cuts `Weg 1\; Hof` in two, so a merge that split the line
    // properly wrote the edit over the wrong component.
    #[test]
    fn an_escaped_semicolon_from_a_client_survives_an_edit() {
        let stored = RICH
            .replace("PF 12;;Weg 1;", "PF 12;;Weg 1\\; Hof;")
            .replace("N:Beispiel;Max;", "N:Beispiel\\;Muster;Max;");
        let merged = edit(&stored, |c| {
            let mut address = c.address().to_vec();
            address[0].street = Some("Weg 2\\".to_string());
            c.set_address(address);
            c.set_last_name(Some("Neu\\".to_string()));
        });
        assert_eq!(
            merged,
            stored
                .replace("Weg 1\\; Hof", "Weg 2\\; Hof")
                .replace("N:Beispiel\\;Muster", "N:Neu\\;Muster")
        );
    }

    #[test]
    fn a_trailing_backslash_does_not_swallow_the_next_component() {
        let merged = edit(RICH, |c| c.set_last_name(Some("Neu\\".to_string())));
        assert_eq!(merged, RICH.replace("N:Beispiel;Max", "N:Neu\\\\;Max"));
    }

    // FN is mandatory, and a contact created without one had none.
    #[test]
    fn a_card_without_fn_gets_one() {
        let stored = RICH.replace("FN:Max Beispiel\r\n", "");
        let merged = edit(&stored, |c| c.set_title(Some("Chef".to_string())));
        assert!(merged.contains("\r\nFN:Max Beispiel\r\n"), "{merged}");
    }

    #[test]
    fn a_label_goes_with_the_grouped_line_it_describes() {
        let grouped = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nitem1.PHOTO;VALUE=uri:https://a/p\r\n\
            item1.X-ABLabel:Bild\r\nitem2.TEL:+1\r\nitem2.X-ABLabel:Boot\r\nEND:VCARD\r\n";
        let mut before = ContactService::parse_vcard(grouped).expect("valid vcard");
        let after = before.clone();
        before.set_photo_url(Some("https://a/p".to_string()));
        assert_eq!(
            ContactService::edited_vcard(&before, &after),
            grouped.replace(
                "item1.PHOTO;VALUE=uri:https://a/p\r\nitem1.X-ABLabel:Bild\r\n",
                ""
            )
        );
    }

    // The parser skips NOTE lines with parameters, so the user never saw this
    // one and a new note must not overwrite it.
    #[test]
    fn a_note_the_editor_did_not_show_is_kept() {
        let hidden = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nNOTE;LANGUAGE=de:alt\r\nEND:VCARD\r\n";
        assert_eq!(
            edit(hidden, |c| c.set_notes(Some("a\nTEL:1".to_string()))),
            hidden.replace("NOTE;", "NOTE:a\\nTEL:1\r\nNOTE;")
        );
    }

    #[test]
    fn a_folded_value_is_replaced_with_its_continuation_lines() {
        let folded = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nNOTE:eins \r\n zwei\r\n\tdrei\r\n\
            X-A:b\r\nREV:20200101T000000Z\r\nEND:VCARD\r\n";
        assert_eq!(
            edit(folded, |c| c.set_notes(Some("neu".to_string()))),
            folded
                .replace("eins \r\n zwei\r\n\tdrei", "neu")
                .replace("20200101T000000Z", "20270115T080000Z")
        );
    }

    #[test]
    fn a_birthday_and_a_photo_replace_the_line_and_its_parameters() {
        let merged = edit(RICH, |c| {
            c.set_birthday(chrono::NaiveDate::from_ymd_opt(1990, 5, 15));
            c.set_photo_url(Some("https://a/p.png".to_string()));
        });
        assert_eq!(
            merged,
            RICH.replace("BDAY;VALUE=date:1980-02-29", "BDAY:19900515")
                .replace(
                    "PHOTO;ENCODING=b;TYPE=JPEG:AAAA\r\n BBBB\r\n CCCC",
                    "PHOTO;VALUE=URI:https://a/p.png"
                )
        );
    }

    #[test]
    fn without_a_complete_stored_body_the_card_is_rendered_from_the_fields() {
        for broken in ["", "BEGIN:VCARD\r\nFN:cut off"] {
            let mut contact = Contact::default();
            contact.set_full_name(Some("Ada".to_string()));
            contact.push_phone(phone("+1", "mobile"));
            contact.set_vcard(broken.to_string());
            let body = ContactService::edited_vcard(&contact, &contact);
            assert!(body.starts_with("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:"));
            assert!(body.contains("\r\nFN:Ada\r\nTEL;TYPE=CELL:+1\r\nEND:VCARD\r\n"));
        }
    }
}
