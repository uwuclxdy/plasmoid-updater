// SPDX-License-Identifier: GPL-3.0-or-later
//
// KNewStuff registry format based on KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use quick_xml::{
    Reader, Writer,
    escape::resolve_predefined_entity,
    events::{BytesEnd, BytesText, Event},
};

use crate::{
    types::ComponentType,
    {Error, Result},
};

use super::{manager::RegistryEntry, utils};

const CLOSING_TAG: &str = "</hotnewstuffregistry>";

const REGISTRY_HEADER: &str =
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE khotnewstuff3>\n<hotnewstuffregistry>\n";

/// Returns a whole registry document holding `entries` (already serialized).
fn registry_document(entries: &str) -> String {
    format!("{REGISTRY_HEADER}{entries}{CLOSING_TAG}\n")
}

/// Returns whether `xml` holds nothing but a byte-order mark and whitespace: a
/// fresh registry with no entry to lose.
fn is_blank(xml: &str) -> bool {
    xml.trim_start_matches('\u{feff}').trim().is_empty()
}

/// An element's text without the surrounding whitespace a pretty-printed
/// document adds, the spelling both the reader and the writer compare.
fn element_text(raw: &str) -> &str {
    raw.trim()
}

/// Raw fields collected from a single `<stuff>` entry during XML parsing.
#[derive(Default)]
pub(super) struct RawEntry {
    name: String,
    version: String,
    id_text: String,
    release_date: String,
    installed_files: Vec<String>,
    uninstalled_files: Vec<String>,
}

impl RawEntry {
    pub(super) fn content_id(&self) -> Option<u64> {
        self.id_text.parse().ok()
    }

    pub(super) fn first_installed_path(&self) -> Option<PathBuf> {
        self.installed_files
            .first()
            .map(|f| PathBuf::from(f.strip_suffix("/*").unwrap_or(f)))
    }

    /// Records one finished element's text into the field it names.
    fn assign(&mut self, element: &str, raw: &str) {
        let value = element_text(raw);
        match element {
            "name" => self.name = value.to_string(),
            "version" => self.version = value.to_string(),
            "id" => self.id_text = value.to_string(),
            "releasedate" => self.release_date = value.to_string(),
            "installedfile" if !value.is_empty() => self.installed_files.push(value.to_string()),
            "uninstalledfile" if !value.is_empty() => {
                self.uninstalled_files.push(value.to_string());
            }
            _ => {}
        }
    }
}

/// Entry data for adding to the registry.
pub(super) struct NewEntry<'a> {
    pub name: &'a str,
    pub component_type: ComponentType,
    pub content_id: u64,
    pub version: &'a str,
    pub download_url: &'a str,
    pub installed_path: &'a Path,
    pub release_date: &'a str,
}

/// Fields to update in a registry entry.
pub(super) struct UpdateFields<'a> {
    pub component_type: ComponentType,
    pub content_id: u64,
    pub new_version: &'a str,
    pub download_url: &'a str,
    pub installed_path: &'a Path,
    pub release_date: &'a str,
    /// Where the component's type sits, which every `installedfile` is
    /// resolved against.
    pub install_dirs: &'a utils::InstallDirs,
}

fn parse_error(detail: impl Into<String>) -> Error {
    Error::Parse {
        what: "knewstuff registry",
        detail: detail.into(),
    }
}

/// Decodes one reference fragment (`&amp;`, `&#233;`, `&#xE9;`) into `text`.
fn decode_ref(text: &mut String, reference: &quick_xml::events::BytesRef<'_>) -> Result<()> {
    let name = reference.as_ref();
    let character = reference
        .resolve_char_ref()
        .map_err(|e| parse_error(format!("invalid character reference &{name};: {e}")))?;
    if let Some(character) = character {
        text.push(character);
        return Ok(());
    }
    let Some(expansion) = resolve_predefined_entity(name) else {
        return Err(parse_error(format!("unresolved entity reference &{name};")));
    };
    text.push_str(expansion);
    Ok(())
}

/// Parses all `<stuff>` entries from registry XML into raw field collections.
///
/// Every element's text is collected from all the fragments quick-xml reports
/// for it — `Event::Text`, `Event::CData` and `Event::GeneralRef` — and decoded
/// once at its end tag, so `A &amp; B` reads as `A & B` instead of as its last
/// fragment.
///
/// Content holding only a byte-order mark and whitespace is an empty registry;
/// any other content without a `hotnewstuffregistry` root element is an error,
/// never zero entries.
pub(super) fn parse_raw_entries(xml: &str) -> Result<Vec<RawEntry>> {
    let mut reader = Reader::from_str(xml);

    let mut entries = Vec::new();
    let mut current_element = String::new();
    let mut text = String::new();
    let mut in_entry = false;
    let mut current = RawEntry::default();
    let mut open = 0usize;
    let mut saw_root = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                open += 1;
                current_element.clear();
                current_element.push_str(e.name().as_ref());
                text.clear();

                if current_element == "hotnewstuffregistry" {
                    saw_root = true;
                } else if current_element == "stuff" {
                    in_entry = true;
                    current = RawEntry::default();
                }
            }
            Ok(Event::Empty(e)) if e.name().as_ref() == "hotnewstuffregistry" => saw_root = true,
            Ok(Event::Text(e)) if in_entry => text.push_str(&e),
            Ok(Event::CData(e)) if in_entry => text.push_str(&e),
            Ok(Event::GeneralRef(e)) if in_entry => decode_ref(&mut text, &e)?,
            Ok(Event::End(e)) => {
                open = open.saturating_sub(1);
                let name = e.name();
                if in_entry {
                    current.assign(name.as_ref(), &text);
                    if name.as_ref() == "stuff" {
                        entries.push(std::mem::take(&mut current));
                        in_entry = false;
                    }
                }
                text.clear();
            }
            Ok(Event::Eof) => {
                if open != 0 {
                    return Err(parse_error(format!(
                        "unexpected end of file inside {open} unclosed element(s)"
                    )));
                }
                if !saw_root && !is_blank(xml) {
                    return Err(parse_error("missing <hotnewstuffregistry> root element"));
                }
                break;
            }
            Err(e) => return Err(parse_error(e.to_string())),
            _ => {}
        }
    }

    Ok(entries)
}

/// Parses all entries from a KNewStuff registry file.
pub(super) fn parse_registry_entries(xml: &str) -> Result<Vec<RegistryEntry>> {
    Ok(parse_raw_entries(xml)?
        .into_iter()
        .filter_map(|raw| {
            let installed_path = raw.first_installed_path()?;
            if raw.name.is_empty() || installed_path.as_os_str().is_empty() {
                return None;
            }
            Some(RegistryEntry {
                name: raw.name,
                version: raw.version,
                installed_path,
                release_date: raw.release_date,
            })
        })
        .collect())
}

/// Creates an empty registry file with the proper XML structure.
pub(super) fn create_empty_registry() -> String {
    registry_document("")
}

/// Escapes special characters for XML text content.
///
/// Returns a borrowed slice when no escaping is needed (the common case),
/// avoiding a heap allocation entirely.
fn escape_xml_text(s: &str) -> Cow<'_, str> {
    let Some(first) = s.find(['&', '<', '>']) else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len() + 4);
    out.push_str(&s[..first]);
    for c in s[first..].chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Adds a new entry to the registry XML.
///
/// Every interpolated value is escaped, so a path or date carrying `&`, `<` or
/// `>` cannot break the document. Blank content and a self-closing root are
/// written as a fresh registry, since neither holds an entry to lose. A
/// document without its closing tag is an error: rebuilding it would drop the
/// entries a truncated registry still holds.
pub(super) fn add_entry(xml: &str, entry: &NewEntry) -> Result<String> {
    let category_id = entry.component_type.category_id();
    let store_url = crate::types::store_page_url(entry.content_id);
    let installed_file =
        utils::registry_installed_file_path(entry.installed_path, entry.component_type);

    let new_entry = format!(
        r#"  <stuff category="{category_id}">
    <name>{name}</name>
    <providerid>api.kde-look.org</providerid>
    <author></author>
    <homepage>{store_url}</homepage>
    <licence></licence>
    <version>{version}</version>
    <rating>0</rating>
    <downloads>0</downloads>
    <installedfile>{installed_file}</installedfile>
    <id>{content_id}</id>
    <releasedate>{release_date}</releasedate>
    <summary></summary>
    <changelog></changelog>
    <preview></preview>
    <previewBig></previewBig>
    <payload>{download_url}</payload>
    <tags></tags>
    <status>installed</status>
  </stuff>
"#,
        category_id = category_id,
        name = escape_xml_text(entry.name),
        store_url = escape_xml_text(&store_url),
        version = escape_xml_text(entry.version),
        installed_file = escape_xml_text(&installed_file),
        content_id = entry.content_id,
        release_date = escape_xml_text(entry.release_date),
        download_url = escape_xml_text(entry.download_url),
    );

    if is_blank(xml) {
        return Ok(registry_document(&new_entry));
    }
    let insert_at = match root_end(xml)? {
        RootEnd::SelfClosing => return Ok(registry_document(&new_entry)),
        RootEnd::ClosingTag(offset) => offset,
    };
    let mut result = String::with_capacity(xml.len() + new_entry.len());
    result.push_str(&xml[..insert_at]);
    result.push_str(&new_entry);
    result.push_str(&xml[insert_at..]);
    Ok(result)
}

/// How a registry document's root element ends.
enum RootEnd {
    /// `<hotnewstuffregistry/>`: a valid registry holding no entry.
    SelfClosing,
    /// The byte offset of `</hotnewstuffregistry>`.
    ClosingTag(usize),
}

/// Returns how the root element ends.
///
/// The parser finds the closing tag, so the literal `</hotnewstuffregistry>`
/// inside a comment, a CDATA section or text can never be mistaken for the
/// root's end.
fn root_end(xml: &str) -> Result<RootEnd> {
    let mut reader = Reader::from_str(xml);
    let mut saw_root = false;

    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.name().as_ref() == "hotnewstuffregistry" {
                    saw_root = true;
                }
            }
            Ok(Event::Empty(e)) => {
                if e.name().as_ref() == "hotnewstuffregistry" {
                    return Ok(RootEnd::SelfClosing);
                }
            }
            Ok(Event::End(e)) => {
                if saw_root && e.name().as_ref() == "hotnewstuffregistry" {
                    return Ok(RootEnd::ClosingTag(before));
                }
            }
            Ok(Event::Eof) => {
                if !saw_root {
                    return Err(parse_error("missing <hotnewstuffregistry> root element"));
                }
                return Err(parse_error(format!("missing {CLOSING_TAG} closing tag")));
            }
            Err(e) => return Err(parse_error(e.to_string())),
            _ => {}
        }
    }
}

/// Updates an existing entry in the registry XML.
/// Returns `Some(new_xml)` if entry was found and updated, `None` if not found.
pub(super) fn update_entry(xml: &str, fields: &UpdateFields<'_>) -> Result<Option<String>> {
    let Some(target) = find_target(xml, fields)? else {
        return Ok(None);
    };

    rewrite_with_updates(xml, &target, fields)
}

/// What an update writes: the `<stuff>` entry it rewrites when one belongs to
/// the install, and every other record of that install it drops.
struct Target {
    /// The entry's index in document order; `None` when no entry belongs to the
    /// install and only the lines recording it elsewhere are dropped.
    entry: Option<usize>,
    /// The ordinal of the entry's `installedfile` that matched, from one.
    file: Option<usize>,
    /// Every other `installedfile`, `(entry, ordinal)`, that names the same
    /// install: a duplicate line in the entry, or a line of another entry it
    /// does not open.
    duplicates: Vec<(usize, usize)>,
    /// Every other entry whose `installedfile` elements all name the same
    /// install: a second record of it, dropped whole.
    duplicate_entries: Vec<usize>,
}

impl Target {
    fn drops_entry(&self, entry: usize) -> bool {
        self.duplicate_entries.contains(&entry)
    }

    fn drops_file(&self, entry: usize, ordinal: usize) -> bool {
        self.duplicates.contains(&(entry, ordinal))
    }
}

/// Locates the `<stuff>` entry an update belongs to, which of that entry's
/// `installedfile` elements matched, and the other records of that install.
///
/// An entry belongs to the install only when its first `installedfile` holding
/// a path (discovery skips an empty one) names it: the normalized resolved
/// install root, the spelling the id cache keys an install by, with no `..`
/// step discovery would refuse, so an entry naming another root's same-named
/// install never answers, and a rewrite never moves a component's record onto
/// the entry of a component another line names. An entry whose first line
/// names another install answers no update of this one, whatever a later line
/// names: the update appends its own record and drops that later line. Of
/// several entries naming the install, the first does. An entry naming a
/// spelling of the install that does not resolve to it, such as the old path
/// of a moved data directory, is no target: the update appends its own record
/// beside it. `uninstalledfile` records files a component removed, so it never
/// names the entry an update belongs to.
///
/// Every other `installedfile` resolving to the install root records the same
/// install again: the rewrite drops an entry all of whose lines do, and drops
/// such a line from any other entry unless it opens that entry. The opening
/// line says whose store id the entry holds, so without it the entry's next
/// install would answer to the id recorded for this one; every reader takes
/// the first entry naming an install, so the line that stays answers nothing.
fn find_target(xml: &str, fields: &UpdateFields<'_>) -> Result<Option<Target>> {
    let resolve = |file: &str| utils::normalize_installed_path(file, fields.install_dirs);
    // The install's own path, keyed as discovery keys it: the `/*` suffix is
    // KNewStuff's spelling of a directory entry, never part of a component
    // path, which may itself end in a folder named `*`.
    let wanted = utils::normalize_path(&fields.install_dirs.resolve(fields.installed_path));
    let entries = installed_files_by_entry(xml)?;

    let listed = entries.iter().enumerate().find_map(|(entry, files)| {
        files
            .iter()
            .enumerate()
            .find(|(_, file)| !file.is_empty())
            .filter(|(_, file)| !has_parent_step(file) && resolve(file) == wanted)
            .map(|(index, _)| (entry, index))
    });
    let Some((entry, index)) = listed else {
        return Ok(None);
    };

    // A line with a `..` step records no component to discovery, which
    // refuses it, so the update drops none from another entry.
    let same = |file: &str| !has_parent_step(file) && resolve(file) == wanted;
    let mut target = Target {
        entry: Some(entry),
        file: Some(index + 1),
        duplicates: Vec::new(),
        duplicate_entries: Vec::new(),
    };
    for (other, files) in entries.iter().enumerate() {
        let opening = files.iter().position(|file| !file.is_empty());
        if other != entry
            && opening.is_some()
            && files
                .iter()
                .filter(|file| !file.is_empty())
                .all(|file| same(file))
        {
            target.duplicate_entries.push(other);
            continue;
        }
        for (other_index, file) in files.iter().enumerate() {
            if Some(other_index) != opening && same(file) {
                target.duplicates.push((other, other_index + 1));
            }
        }
    }
    Ok(Some(target))
}

/// The document with every line recording `fields`' install dropped from an
/// entry whose first `installedfile` names another install, or `None` when no
/// line records it there: the entry keeps its own record and fields, and the
/// caller appends this install's own.
///
/// Only a line discovery would read records the install: one with no `..`
/// step, resolving to its install root. A line spelling a `..` step names no
/// component to discovery, so another entry keeps it; the store-id cache does
/// read it, and the line stays as it is.
pub(super) fn drop_stale_lines(xml: &str, fields: &UpdateFields<'_>) -> Result<Option<String>> {
    let resolve = |file: &str| utils::normalize_installed_path(file, fields.install_dirs);
    let wanted = utils::normalize_path(&fields.install_dirs.resolve(fields.installed_path));
    let entries = installed_files_by_entry(xml)?;
    let mut duplicates = Vec::new();
    for (entry_index, entry) in entries.iter().enumerate() {
        for (index, file) in entry.iter().enumerate() {
            if has_parent_step(file) {
                continue;
            }
            if resolve(file) == wanted {
                duplicates.push((entry_index, index + 1));
            }
        }
    }
    if duplicates.is_empty() {
        return Ok(None);
    }
    let target = Target {
        entry: None,
        file: None,
        duplicates,
        duplicate_entries: Vec::new(),
    };
    rewrite_with_updates(xml, &target, fields)
}

/// Whether `file` takes a `..` step, which discovery refuses an entry for.
fn has_parent_step(file: &str) -> bool {
    Path::new(file)
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
}

/// Every `<stuff>` entry in document order, as its `installedfile` values. An
/// entry's file ordinal is its index in its vector plus one, empty elements
/// included, which is how the rewrite counts them.
fn installed_files_by_entry(xml: &str) -> Result<Vec<Vec<String>>> {
    let mut reader = Reader::from_str(xml);

    let mut current_element = String::new();
    let mut text = String::new();
    let mut entries: Vec<Vec<String>> = Vec::new();
    let mut in_entry = false;
    let mut open = 0usize;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                open += 1;
                current_element.clear();
                current_element.push_str(e.name().as_ref());
                text.clear();

                if current_element == "stuff" {
                    in_entry = true;
                    entries.push(Vec::new());
                }
            }
            Ok(Event::Empty(e)) if in_entry && e.name().as_ref() == "installedfile" => {
                if let Some(entry) = entries.last_mut() {
                    entry.push(String::new());
                }
            }
            Ok(Event::Text(e)) if in_entry && current_element == "installedfile" => {
                text.push_str(&e);
            }
            Ok(Event::CData(e)) if in_entry && current_element == "installedfile" => {
                text.push_str(&e);
            }
            Ok(Event::GeneralRef(e)) if in_entry && current_element == "installedfile" => {
                decode_ref(&mut text, &e)?;
            }
            Ok(Event::End(e)) => {
                open = open.saturating_sub(1);
                let name = e.name();
                if in_entry
                    && name.as_ref() == "installedfile"
                    && let Some(entry) = entries.last_mut()
                {
                    entry.push(element_text(&text).to_string());
                }
                if in_entry && name.as_ref() == "stuff" {
                    in_entry = false;
                }
                text.clear();
            }
            Ok(Event::Eof) => {
                if open != 0 {
                    return Err(parse_error(format!(
                        "unexpected end of file inside {open} unclosed element(s)"
                    )));
                }
                break;
            }
            Err(e) => return Err(parse_error(e.to_string())),
            _ => {}
        }
    }

    Ok(entries)
}

/// Writes `event` to `writer`. A fn, not a closure: `Event` borrows from the
/// caller's locals, and a closure would pin one lifetime across all call sites.
fn write_event(writer: &mut Writer<Vec<u8>>, event: Event<'_>) -> Result<()> {
    writer
        .write_event(event)
        .map_err(|e| parse_error(format!("serialization failed: {e}")))
}

/// Writes the whitespace `indent` holds back, if any.
fn flush_indent(writer: &mut Writer<Vec<u8>>, indent: &mut Option<BytesText<'_>>) -> Result<()> {
    match indent.take() {
        Some(text) => write_event(writer, Event::Text(text)),
        None => Ok(()),
    }
}

/// Rewrites the registry XML, updating fields in the target entry.
///
/// Every other event is written back exactly as read, so foreign entries stay
/// byte-for-byte identical. Only elements inside the target `<stuff>` are
/// candidates: an element at root level or inside another entry is never
/// rewritten. A replaced element's whole content is replaced — whatever
/// fragment count or nested markup its old value had, and whether it was
/// self-closing — and only the `installedfile` that matched is rewritten;
/// `uninstalledfile` never is. The other records of the install `target`
/// names (duplicate `installedfile` lines and whole duplicate entries) are
/// dropped with the whitespace that indents them. With no target entry,
/// nothing is rewritten and only those records are dropped.
fn rewrite_with_updates<'a>(
    xml: &str,
    target: &Target,
    fields: &'a UpdateFields<'_>,
) -> Result<Option<String>> {
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Vec::new());

    let mut current_element = String::new();
    let mut entry_index: Option<usize> = None;
    // the depth of the `<stuff>`, and of the target one, the reader is inside
    let mut entry_depth: Option<usize> = None;
    let mut target_depth: Option<usize> = None;
    let mut installed_ordinal = 0usize;
    let mut depth = 0usize;
    let mut replacing_at: Option<usize> = None;
    let mut replacement: Option<Cow<'a, str>> = None;
    // the depth of a duplicate record dropped whole while the reader is in it
    let mut dropping_at: Option<usize> = None;
    // whitespace written only once the next event shows it does not indent a
    // dropped record
    let mut indent: Option<BytesText<'_>> = None;
    let mut closed = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if replacing_at.is_some() || dropping_at.is_some() {
                    continue;
                }
                current_element.clear();
                current_element.push_str(e.name().as_ref());
                if current_element == "stuff" {
                    let index = entry_index.map_or(0, |index| index + 1);
                    entry_index = Some(index);
                    installed_ordinal = 0;
                    if target.drops_entry(index) {
                        indent = None;
                        dropping_at = Some(depth);
                        continue;
                    }
                    entry_depth = Some(depth);
                    if Some(index) == target.entry {
                        target_depth = Some(depth);
                    }
                } else if let (Some(index), Some(_)) = (entry_index, entry_depth) {
                    if current_element == "installedfile" {
                        installed_ordinal += 1;
                        if target.drops_file(index, installed_ordinal) {
                            indent = None;
                            dropping_at = Some(depth);
                            continue;
                        }
                    }
                    let replace = target_depth.is_some()
                        && if current_element == "installedfile" {
                            Some(installed_ordinal) == target.file
                        } else {
                            get_field_replacement(&current_element, fields).is_some()
                        };
                    if replace {
                        replacement = get_field_replacement(&current_element, fields);
                        replacing_at = Some(depth);
                    }
                }
                flush_indent(&mut writer, &mut indent)?;
                write_event(&mut writer, Event::Start(e))?;
            }
            Ok(Event::Empty(e)) => {
                if replacing_at.is_some() || dropping_at.is_some() {
                    continue;
                }
                current_element.clear();
                current_element.push_str(e.name().as_ref());
                let replace = match (entry_index, entry_depth) {
                    (Some(index), Some(_)) if current_element == "installedfile" => {
                        installed_ordinal += 1;
                        if target.drops_file(index, installed_ordinal) {
                            indent = None;
                            continue;
                        }
                        target_depth.is_some() && Some(installed_ordinal) == target.file
                    }
                    _ => {
                        target_depth.is_some()
                            && current_element != "stuff"
                            && get_field_replacement(&current_element, fields).is_some()
                    }
                };
                flush_indent(&mut writer, &mut indent)?;
                if !replace {
                    write_event(&mut writer, Event::Empty(e))?;
                    continue;
                }
                let value = get_field_replacement(&current_element, fields);
                let end = BytesEnd::new(current_element.clone());
                write_event(&mut writer, Event::Start(e))?;
                if let Some(value) = value {
                    write_event(&mut writer, Event::Text(BytesText::new(&value)))?;
                }
                write_event(&mut writer, Event::End(end))?;
            }
            Ok(Event::Text(e)) => {
                if replacing_at.is_some() || dropping_at.is_some() {
                    continue;
                }
                flush_indent(&mut writer, &mut indent)?;
                if e.bytes().all(|byte| byte.is_ascii_whitespace()) {
                    indent = Some(e);
                } else {
                    write_event(&mut writer, Event::Text(e))?;
                }
            }
            Ok(Event::End(e)) => {
                let is_root = e.name().as_ref() == "hotnewstuffregistry";
                let closes_target = target_depth == Some(depth);
                let closes_entry = entry_depth == Some(depth);
                let closes_replacement = replacing_at == Some(depth);
                let closes_dropped = dropping_at == Some(depth);
                depth = depth.saturating_sub(1);
                if dropping_at.is_some() {
                    if closes_dropped {
                        dropping_at = None;
                    }
                    continue;
                }
                if closes_replacement {
                    if let Some(value) = replacement.take() {
                        write_event(&mut writer, Event::Text(BytesText::new(&value)))?;
                    }
                    replacing_at = None;
                }
                if replacing_at.is_some() {
                    continue;
                }
                if closes_target {
                    target_depth = None;
                }
                if closes_entry {
                    entry_depth = None;
                }
                if is_root {
                    closed = true;
                }
                flush_indent(&mut writer, &mut indent)?;
                write_event(&mut writer, Event::End(e))?;
            }
            Ok(Event::Eof) => {
                flush_indent(&mut writer, &mut indent)?;
                break;
            }
            Ok(event) => {
                if replacing_at.is_none() && dropping_at.is_none() {
                    flush_indent(&mut writer, &mut indent)?;
                    write_event(&mut writer, event)?;
                }
            }
            Err(e) => return Err(parse_error(e.to_string())),
        }
    }

    if !closed {
        return Err(parse_error(format!("missing {CLOSING_TAG} closing tag")));
    }

    let result = String::from_utf8(writer.into_inner())
        .map_err(|e| parse_error(format!("invalid utf8: {e}")))?;
    Ok(Some(result))
}

/// Returns the replacement value for a field being updated, or None if no replacement.
///
/// Returns borrowed slices where possible to avoid allocation for fields that
/// are already owned by the caller (`version`, `payload`, `releasedate`, `status`).
/// Only `id` (integer formatting) and `installedfile` (path formatting) allocate.
fn get_field_replacement<'a>(element_name: &str, fields: &'a UpdateFields) -> Option<Cow<'a, str>> {
    match element_name {
        "version" => Some(Cow::Borrowed(fields.new_version)),
        "id" => Some(Cow::Owned(fields.content_id.to_string())),
        "payload" => Some(Cow::Borrowed(fields.download_url)),
        "releasedate" => Some(Cow::Borrowed(fields.release_date)),
        "status" => Some(Cow::Borrowed("installed")),
        "installedfile" => Some(Cow::Owned(utils::registry_installed_file_path(
            fields.installed_path,
            fields.component_type,
        ))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// No install folder known: every `installedfile` names itself.
    static NO_DIRS: std::sync::LazyLock<utils::InstallDirs> =
        std::sync::LazyLock::new(utils::InstallDirs::default);

    /// The wallpaper install folders below the data root `/d`, built from no
    /// host directory.
    fn wallpaper_dirs() -> utils::InstallDirs {
        utils::InstallDirs::system(ComponentType::Wallpaper, &[PathBuf::from("/d")])
    }

    fn new_entry(installed_path: &Path) -> NewEntry<'_> {
        NewEntry {
            name: "Fake & Caf<é>",
            component_type: ComponentType::ColorScheme,
            content_id: 7,
            version: "1.0 & beta",
            download_url: "https://example.test/dl?a=1&b=2",
            installed_path,
            release_date: "2026-01-01 & later",
        }
    }

    fn update_fields(installed_path: &Path) -> UpdateFields<'_> {
        UpdateFields {
            component_type: ComponentType::ColorScheme,
            content_id: 777,
            new_version: "2.0",
            download_url: "https://example.test/dl?new=1",
            installed_path,
            release_date: "2026-02-02",
            install_dirs: &NO_DIRS,
        }
    }

    #[test]
    fn entities_decode_and_fragments_append_in_every_read_field() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake &amp; Caf&#233; &lt;lit&gt; &quot;q&quot; &#xE9;</name>
    <version>1.0 &amp; beta</version>
    <releasedate>2026-01-01&amp;later</releasedate>
    <installedfile>/home/u/my&amp;dir/f/metadata.json</installedfile>
    <uninstalledfile>/home/u/gone&amp;old/f</uninstalledfile>
    <id>999001</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let entries = parse_raw_entries(xml).unwrap();

        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.name, "Fake & Café <lit> \"q\" é");
        assert_eq!(entry.version, "1.0 & beta");
        assert_eq!(entry.release_date, "2026-01-01&later");
        assert_eq!(
            entry.installed_files,
            vec!["/home/u/my&dir/f/metadata.json"]
        );
        assert_eq!(entry.uninstalled_files, vec!["/home/u/gone&old/f"]);
        assert_eq!(entry.id_text, "999001");
    }

    #[test]
    fn add_entry_escapes_every_interpolated_value() {
        let entry = new_entry(Path::new("/tmp/a&b<scheme>"));

        let out = add_entry(&create_empty_registry(), &entry).unwrap();

        assert!(
            out.contains("/tmp/a&amp;b&lt;scheme&gt;/metadata.json"),
            "{out}"
        );
        assert!(
            out.contains("<releasedate>2026-01-01 &amp; later</releasedate>"),
            "{out}"
        );
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed[0].name, "Fake & Caf<é>");
        assert_eq!(parsed[0].version, "1.0 & beta");
        assert_eq!(parsed[0].release_date, "2026-01-01 & later");
        assert_eq!(
            parsed[0].installed_files,
            vec!["/tmp/a&b<scheme>/metadata.json"]
        );
    }

    #[test]
    fn add_entry_writes_the_store_page_homepage() {
        let entry = new_entry(Path::new("/tmp/scheme"));

        let out = add_entry(&create_empty_registry(), &entry).unwrap();

        let (_, rest) = out.split_once("<homepage>").unwrap();
        let (homepage, _) = rest.split_once("</homepage>").unwrap();
        assert_eq!(homepage, "https://store.kde.org/p/7");
    }

    #[test]
    fn add_entry_refuses_a_registry_without_its_closing_tag() {
        let truncated = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE khotnewstuff3>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Foreign</name>
    <installedfile>/home/u/foreign/metadata.json</installedfile>
    <id>1</id>
  </stuff>"#;

        let err = add_entry(truncated, &new_entry(Path::new("/tmp/a"))).unwrap_err();

        assert_eq!(
            err.to_string(),
            "failed to parse knewstuff registry: missing </hotnewstuffregistry> closing tag"
        );
    }

    #[test]
    fn update_matches_installedfile_never_uninstalledfile() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Other</name>
    <version>1.0</version>
    <installedfile>/home/u/other/Other.colors</installedfile>
    <uninstalledfile>/home/u/target/Target.colors</uninstalledfile>
    <id>111</id>
  </stuff>
  <stuff category="112">
    <name>Target</name>
    <version>1.0</version>
    <installedfile>/home/u/target/Target.colors</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let out = update_entry(
            xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id_text, "111");
        assert_eq!(parsed[0].version, "1.0");
        assert_eq!(
            parsed[0].uninstalled_files,
            vec!["/home/u/target/Target.colors"]
        );
        assert_eq!(parsed[1].id_text, "777");
        assert_eq!(parsed[1].version, "2.0");
    }

    /// A registry holding two same-dir entries under different roots: the
    /// update rewrites only the entry whose `installedfile` names the
    /// component's own install path.
    #[test]
    fn update_targets_the_entry_whose_installedfile_names_the_install_path() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/usr/local/share/color-schemes/Fake.colors</installedfile>
    <id>111</id>
  </stuff>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/usr/share/color-schemes/Fake.colors</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let fields = UpdateFields {
            component_type: ComponentType::ColorScheme,
            content_id: 777,
            new_version: "2.0",
            download_url: "https://example.test/dl?new=1",
            installed_path: Path::new("/usr/share/color-schemes/Fake.colors"),
            release_date: "2026-02-02",
            install_dirs: &NO_DIRS,
        };
        let out = update_entry(xml, &fields).unwrap().unwrap();

        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(
            parsed[0].id_text, "111",
            "the other root's entry was rewritten"
        );
        assert_eq!(
            parsed[1].id_text, "777",
            "the own root's entry was not rewritten"
        );
    }

    /// A folder named `*` is one component with its own path, never a `/*`
    /// suffix: an entry naming its metadata file resolves to it, and the
    /// update rewrites that entry instead of appending a second.
    #[test]
    fn a_folder_named_like_the_wildcard_is_its_own_install_path() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>F</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/*/metadata.json</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let mut fields = update_fields(Path::new("/d/wallpapers/*"));
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        let out = update_entry(xml, &fields).unwrap().unwrap();

        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 1, "the update appended a duplicate:\n{out}");
        assert_eq!(parsed[0].id_text, "777");
        assert_eq!(parsed[0].installed_files, vec!["/d/wallpapers/*/*"]);
    }

    /// A sibling whose folder name starts with this install's is another
    /// component: the write compares whole install paths, so neither
    /// direction takes the other's entry or line.
    #[test]
    fn an_update_never_takes_a_siblings_entry() {
        for (entry, updated) in [
            ("/d/wallpapers/Forest/*", "/d/wallpapers/F"),
            ("/d/wallpapers/F/*", "/d/wallpapers/Forest"),
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Other</name>
    <version>1.0</version>
    <installedfile>{entry}</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#
            );
            let dirs = wallpaper_dirs();
            let mut fields = update_fields(Path::new(updated));
            fields.component_type = ComponentType::Wallpaper;
            fields.install_dirs = &dirs;

            assert_eq!(
                update_entry(&xml, &fields).unwrap(),
                None,
                "updating {updated} took the entry of {entry}"
            );
            assert_eq!(
                drop_stale_lines(&xml, &fields).unwrap(),
                None,
                "updating {updated} dropped the line of {entry}"
            );
        }
    }

    /// A user registry entry recorded under a spelling normalization cannot
    /// fold — the old path of a moved data directory — names no entry of this
    /// install: the update leaves it as it is and appends its own record.
    #[test]
    fn an_update_appends_beside_an_entry_of_an_old_spelling() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/home/u/.local/share/color-schemes/Fake.colors</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let installed = Path::new("/data/u/share/color-schemes/Fake.colors");
        let fields = update_fields(installed);

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the old spelling's entry was rewritten"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "the old spelling's line was dropped"
        );

        let appended = add_entry(xml, &new_entry(installed)).unwrap();
        let parsed = parse_raw_entries(&appended).unwrap();
        assert_eq!(parsed.len(), 2, "the old record was not kept:\n{appended}");
        assert_eq!(parsed[0].id_text, "111");
        assert_eq!(parsed[0].version, "1.0");
        assert_eq!(
            parsed[0].installed_files,
            vec!["/home/u/.local/share/color-schemes/Fake.colors"]
        );
        assert_eq!(parsed[1].id_text, "7");
    }

    /// A component folder named like a folder above the data directory (the
    /// user's home) names every line of the registry as a path segment, and
    /// none of them is its record: the update leaves them as they are and
    /// appends its own.
    #[test]
    fn a_component_named_like_the_home_directory_takes_no_entry() {
        let data = PathBuf::from("/home/nova/.local/share");
        let home = PathBuf::from("/home/nova");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="132">
    <name>Beta</name>
    <version>1.0</version>
    <installedfile>/home/nova/.local/share/icons/Beta/*</installedfile>
    <id>1</id>
  </stuff>
  <stuff category="114">
    <name>Gamma</name>
    <version>1.0</version>
    <installedfile>/home/nova/.local/share/aurorae/themes/Gamma/*</installedfile>
    <id>2</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let dirs = utils::InstallDirs::user_between(
            ComponentType::AuroraeDecoration,
            &[data.clone(), home.clone()],
            &home,
            &home.join(".config"),
            &data,
        );
        let installed = data.join("aurorae/themes/nova");
        let mut fields = update_fields(&installed);
        fields.component_type = ComponentType::AuroraeDecoration;
        fields.install_dirs = &dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the update took an entry naming the home directory"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "the update dropped a line naming the home directory"
        );
    }

    /// A link to the install's data directory: a record written at the linked
    /// spelling, or at the home directory's `.icons` while the update runs in
    /// the data directory, names another path than this install's, so the
    /// update leaves it alone and appends its own.
    #[test]
    fn a_linked_spelling_of_an_install_folder_takes_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("share");
        let home = dir.path().join("home");
        fs::create_dir_all(data.join("icons/Same")).unwrap();
        fs::create_dir_all(home.join(".icons/Same")).unwrap();
        let old = dir.path().join("old-share");
        std::os::unix::fs::symlink(&data, &old).unwrap();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="132">
    <name>Same</name>
    <version>1.0</version>
    <installedfile>{}/icons/Same/*</installedfile>
    <id>7001</id>
  </stuff>
</hotnewstuffregistry>
"#,
            old.display()
        );
        for (component_type, installed) in [
            (ComponentType::CursorTheme, home.join(".icons/Same")),
            (ComponentType::IconTheme, home.join(".icons/Same")),
            (ComponentType::IconTheme, data.join("icons/Same")),
        ] {
            let dirs = utils::InstallDirs::user_between(
                component_type,
                &[data.clone(), home.clone()],
                &home,
                &dir.path().join("config"),
                &data,
            );
            let mut fields = update_fields(&installed);
            fields.component_type = component_type;
            fields.install_dirs = &dirs;

            assert_eq!(
                update_entry(&xml, &fields).unwrap(),
                None,
                "{component_type} at {} took the linked spelling's entry",
                installed.display()
            );
            assert_eq!(
                drop_stale_lines(&xml, &fields).unwrap(),
                None,
                "{component_type} at {} dropped the linked spelling's entry",
                installed.display()
            );
        }
    }

    /// A registry entry whose `installedfile` reaches the install through a
    /// `..` step is one discovery refuses, so no write picks the entry: the
    /// update appends its own record and leaves that line as it is.
    #[test]
    fn an_update_appends_beside_an_installedfile_with_a_parent_step() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/F/../F/metadata.json</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let dirs = wallpaper_dirs();
        let mut fields = update_fields(Path::new("/d/wallpapers/F"));
        fields.install_dirs = &dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "a write rewrote an entry spelling its install with `..`"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "a write dropped a line spelling its install with `..`"
        );
    }

    /// A line spelling an install with a `..` step records no component to
    /// discovery, so another entry keeps it even though it folds to this
    /// install's own path; the store-id cache does read it.
    #[test]
    fn an_update_keeps_a_later_line_spelled_with_a_parent_step() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>B</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/B/metadata.json</installedfile>
    <id>42</id>
  </stuff>
  <stuff category="299">
    <name>C</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/C/*</installedfile>
    <installedfile>/d/wallpapers/X/../B/*</installedfile>
    <id>43</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let mut fields = update_fields(Path::new("/d/wallpapers/B"));
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        let out = update_entry(xml, &fields).unwrap().unwrap();
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 2, "{out}");
        assert_eq!(parsed[0].id_text, "777");
        assert_eq!(parsed[0].version, "2.0");
        assert_eq!(
            parsed[1].id_text, "43",
            "the other entry was dropped: {out}"
        );
        assert_eq!(
            parsed[1].installed_files,
            vec!["/d/wallpapers/C/*", "/d/wallpapers/X/../B/*"],
            "the update dropped a line spelled with `..`"
        );
    }

    /// An entry whose every line spells the install with a `..` step is no
    /// record of it to discovery, so the update keeps it whole.
    #[test]
    fn an_update_keeps_an_entry_whose_lines_all_use_a_parent_step() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>B</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/B/metadata.json</installedfile>
    <id>42</id>
  </stuff>
  <stuff category="299">
    <name>Stale</name>
    <version>0.9</version>
    <installedfile>/d/wallpapers/X/../B/*</installedfile>
    <installedfile>/d/wallpapers/Y/../B/metadata.json</installedfile>
    <id>43</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let mut fields = update_fields(Path::new("/d/wallpapers/B"));
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        let out = update_entry(xml, &fields).unwrap().unwrap();
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 2, "the update dropped the entry whole: {out}");
        assert_eq!(parsed[1].id_text, "43");
        assert_eq!(
            parsed[1].installed_files,
            vec![
                "/d/wallpapers/X/../B/*",
                "/d/wallpapers/Y/../B/metadata.json"
            ],
            "the update dropped a line spelled with `..`"
        );
    }

    /// Two entries of this registry name one old directory, and neither
    /// resolves to this install: the update appends instead of guessing which
    /// record is the stale one.
    #[test]
    fn update_appends_when_two_entries_name_the_directory() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/home/u/first/color-schemes/Fake.colors</installedfile>
    <id>111</id>
  </stuff>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/home/u/second/color-schemes/Fake.colors</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let fields = update_fields(Path::new("/data/u/share/color-schemes/Fake.colors"));

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the update took an entry by its directory name"
        );
        let appended = add_entry(
            xml,
            &new_entry(Path::new("/data/u/share/color-schemes/Fake.colors")),
        )
        .unwrap();
        assert_eq!(
            parse_raw_entries(&appended).unwrap().len(),
            3,
            "the new record was not appended"
        );
    }

    /// Two entries of this registry name one install in spellings that do not
    /// normalize to it (a moved data directory): neither is this install's
    /// record, so the update leaves both as they are and appends its own.
    #[test]
    fn an_update_appends_beside_two_entries_naming_one_moved_install() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/moved/share/plasma/wallpapers/FakeForest/metadata.json</installedfile>
    <id>111</id>
  </stuff>
  <stuff category="299">
    <name>Fake again</name>
    <version>0.9</version>
    <installedfile>/moved/share/plasma/wallpapers/FakeForest/*</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let installed = Path::new("/d/wallpapers/FakeForest");
        let mut fields = update_fields(installed);
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the update took a moved spelling's entry"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "the update dropped a moved spelling's line"
        );

        let entry = NewEntry {
            name: "Fake",
            component_type: ComponentType::Wallpaper,
            content_id: 7,
            version: "2.0",
            download_url: "https://example.test/dl",
            installed_path: installed,
            release_date: "2026-01-01",
        };
        let appended = add_entry(xml, &entry).unwrap();
        let parsed = parse_raw_entries(&appended).unwrap();
        assert_eq!(
            parsed.len(),
            3,
            "the old records were not kept:\n{appended}"
        );
        assert_eq!(parsed[0].id_text, "111");
        assert_eq!(parsed[1].id_text, "222");
        assert_eq!(parsed[2].id_text, "7");
    }

    /// The user install folders of `component_type` for a home `/h`, a config
    /// directory `/c` and a data directory `/d`, built from no host directory.
    fn user_dirs(component_type: ComponentType) -> utils::InstallDirs {
        let [data, config, home] = ["/d", "/c", "/h"].map(PathBuf::from);
        utils::InstallDirs::user_between(
            component_type,
            &[data.clone(), config.clone(), home.clone()],
            &home,
            &config,
            &data,
        )
    }

    /// Two themes of one name, one in the home directory's `.icons` and one in
    /// the data directory, are two components of one run: an update of the one
    /// no entry lists never takes the other's entry by name, nor drops its line.
    #[test]
    fn an_update_never_takes_the_entry_of_a_live_install_of_the_same_name() {
        for component_type in [ComponentType::IconTheme, ComponentType::CursorTheme] {
            let dirs = user_dirs(component_type);
            for (listed, updated) in [("/h/.icons/F", "/d/icons/F"), ("/d/icons/F", "/h/.icons/F")]
            {
                let xml = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="132">
    <name>F</name>
    <version>1.0</version>
    <installedfile>{listed}/*</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#
                );
                let mut fields = update_fields(Path::new(updated));
                fields.component_type = component_type;
                fields.install_dirs = &dirs;

                assert_eq!(
                    update_entry(&xml, &fields).unwrap(),
                    None,
                    "{component_type}: updating {updated} rewrote the entry of {listed}"
                );
                assert_eq!(
                    drop_stale_lines(&xml, &fields).unwrap(),
                    None,
                    "{component_type}: updating {updated} dropped the line of {listed}"
                );
            }
        }
    }

    /// Two types whose registries are one file through a link, each with a
    /// component folder of the same name: updating the one with no entry never
    /// rewrites the other's record, whether that record sits in a data
    /// directory or in the home directory's `.icons`, and whether or not the
    /// entry records a category.
    #[test]
    fn an_update_never_rewrites_another_types_component_of_the_same_name() {
        let dirs = user_dirs(ComponentType::AuroraeDecoration);
        for (category, entry) in [
            (r#" category="132""#, "/d/icons/SharedName/*"),
            (r#" category="132""#, "/h/.icons/SharedName/*"),
            ("", "/d/icons/SharedName/*"),
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff{category}>
    <name>SharedName</name>
    <version>1.0</version>
    <installedfile>{entry}</installedfile>
    <id>7001</id>
  </stuff>
</hotnewstuffregistry>
"#
            );
            let mut fields = update_fields(Path::new("/d/aurorae/themes/SharedName"));
            fields.component_type = ComponentType::AuroraeDecoration;
            fields.install_dirs = &dirs;

            assert_eq!(
                update_entry(&xml, &fields).unwrap(),
                None,
                "the update rewrote the record of {entry} ({category})"
            );
            assert_eq!(
                drop_stale_lines(&xml, &fields).unwrap(),
                None,
                "the update dropped the record of {entry} ({category})"
            );
        }
    }

    /// A record of another type's live component is left alone even when the
    /// entry spells it under a data directory this run reaches only through a
    /// link: the linked folder still names the other type's component.
    #[test]
    fn an_update_never_rewrites_another_types_component_under_a_linked_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("share");
        fs::create_dir_all(data.join("icons/SharedName")).unwrap();
        fs::create_dir_all(data.join("wallpapers")).unwrap();
        let old = dir.path().join("old-share");
        std::os::unix::fs::symlink(&data, &old).unwrap();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="132">
    <name>SharedName</name>
    <version>1.0</version>
    <installedfile>{}/icons/SharedName/*</installedfile>
    <id>7001</id>
  </stuff>
</hotnewstuffregistry>
"#,
            old.display()
        );
        let installed = data.join("wallpapers/SharedName");
        let dirs = utils::InstallDirs::user_between(
            ComponentType::Wallpaper,
            std::slice::from_ref(&data),
            &dir.path().join("home"),
            &dir.path().join("config"),
            &data,
        );
        let mut fields = update_fields(&installed);
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &dirs;

        assert_eq!(
            update_entry(&xml, &fields).unwrap(),
            None,
            "the update rewrote the icon theme's record"
        );
        assert_eq!(
            drop_stale_lines(&xml, &fields).unwrap(),
            None,
            "the update dropped the icon theme's record"
        );
    }

    /// An entry naming an install under a system folder this update does not
    /// run in is left alone, whatever store category it records: its path is
    /// not this install's, and nothing reads the category.
    #[test]
    fn an_entry_naming_another_system_folder_is_left_alone() {
        let dirs = user_dirs(ComponentType::IconTheme);
        for category in [r#" category="132""#, r#" category="107""#, ""] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff{category}>
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/usr/share/icons/Fake/*</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#
            );
            let mut fields = update_fields(Path::new("/d/icons/Fake"));
            fields.component_type = ComponentType::IconTheme;
            fields.install_dirs = &dirs;

            assert_eq!(
                update_entry(&xml, &fields).unwrap(),
                None,
                "the update rewrote a record under another folder ({category})"
            );
            assert_eq!(
                drop_stale_lines(&xml, &fields).unwrap(),
                None,
                "the update dropped a record under another folder ({category})"
            );
        }
    }

    /// A stale entry inside a data directory names a place that is no
    /// component, never this install: the update leaves it as it is and
    /// appends its own record.
    #[test]
    fn an_entry_naming_no_component_inside_a_data_directory_appends() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/d/elsewhere/Fake.colors</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let dirs = user_dirs(ComponentType::ColorScheme);
        let installed = Path::new("/d/color-schemes/Fake.colors");
        let mut fields = update_fields(installed);
        fields.install_dirs = &dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the stale entry was rewritten"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "the stale entry was dropped"
        );

        let appended = add_entry(xml, &new_entry(installed)).unwrap();
        let parsed = parse_raw_entries(&appended).unwrap();
        assert_eq!(
            parsed.len(),
            2,
            "the stale record was not kept:\n{appended}"
        );
        assert_eq!(parsed[0].id_text, "111");
        assert_eq!(parsed[0].installed_files, vec!["/d/elsewhere/Fake.colors"]);
        assert_eq!(parsed[1].id_text, "7");
    }

    /// An entry naming a file inside the install does not resolve to the
    /// install: only trailing metadata segments name a package folder, so
    /// discovery reads no component there. The update leaves that line alone
    /// and appends its own record.
    #[test]
    fn an_entry_naming_a_file_inside_the_install_keeps_its_line() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>F</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/F/extra.png</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let installed = Path::new("/d/wallpapers/F");
        let mut fields = update_fields(installed);
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "the update took an entry naming a file inside the install"
        );
        assert_eq!(
            drop_stale_lines(xml, &fields).unwrap(),
            None,
            "the update dropped a line naming a file inside the install"
        );

        let entry = NewEntry {
            name: "F",
            component_type: ComponentType::Wallpaper,
            content_id: 7,
            version: "2.0",
            download_url: "https://example.test/dl",
            installed_path: installed,
            release_date: "2026-01-01",
        };
        let appended = add_entry(xml, &entry).unwrap();
        let parsed = parse_raw_entries(&appended).unwrap();
        assert_eq!(parsed.len(), 2, "the old line was not kept:\n{appended}");
        assert_eq!(parsed[0].installed_files, vec!["/d/wallpapers/F/extra.png"]);
        assert_eq!(parsed[1].id_text, "7");
    }

    /// The line that opens another entry says whose store id the entry holds:
    /// dropping it would hand that id to the entry's next install, so it stays
    /// while the entry names anything else, whatever its spelling.
    #[test]
    fn update_keeps_the_line_that_opens_an_entry_naming_another_install_too() {
        for opening in ["/d/wallpapers/B/*", "/d/wallpapers/X/../B/*"] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>B</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/B/metadata.json</installedfile>
    <id>111</id>
  </stuff>
  <stuff category="299">
    <name>B and C</name>
    <version>1.0</version>
    <installedfile>{opening}</installedfile>
    <installedfile>/d/wallpapers/C/*</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#
            );
            let install_dirs = wallpaper_dirs();
            let mut fields = update_fields(Path::new("/d/wallpapers/B"));
            fields.component_type = ComponentType::Wallpaper;
            fields.install_dirs = &install_dirs;

            let out = update_entry(&xml, &fields).unwrap().unwrap();

            let parsed = parse_raw_entries(&out).unwrap();
            assert_eq!(parsed.len(), 2, "{out}");
            assert_eq!(parsed[0].id_text, "777");
            assert_eq!(parsed[1].id_text, "111");
            assert_eq!(
                parsed[1].installed_files,
                vec![opening, "/d/wallpapers/C/*"],
                "the opening line was dropped"
            );
        }
    }

    /// A pretty-printed `installedfile` carries whitespace inside the element:
    /// the write side trims it as the read side does, so it rewrites the entry
    /// instead of appending a duplicate.
    #[test]
    fn update_matches_an_installedfile_holding_surrounding_whitespace() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<hotnewstuffregistry>\n  <stuff category=\"112\">\n    <name>Target</name>\n    <version>1.0</version>\n    <installedfile>\n      /home/u/target/Target.colors\n    </installedfile>\n    <id>222</id>\n  </stuff>\n</hotnewstuffregistry>\n";

        let out = update_entry(
            xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 1, "the update appended a duplicate:\n{out}");
        assert_eq!(parsed[0].id_text, "777");
        assert_eq!(parsed[0].version, "2.0");
    }

    /// Every other record of the install, whatever its spelling, goes: a
    /// duplicate line in the entry, a second entry that names nothing else (an
    /// empty line names nothing), and the later line of an entry another
    /// install opens. The first entry keeps its other file, and every other
    /// entry stays byte for byte, one this install opens for another included.
    #[test]
    fn update_drops_every_other_record_of_the_install_with_its_indentation() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Foreign</name>
    <installedfile>/d/wallpapers/G/metadata.json</installedfile>
    <id>1</id>
  </stuff>
  <stuff category="299">
    <name>F</name>
    <version>1.0</version>
    <installedfile>/d/wallpapers/F/metadata.json/metadata.json</installedfile>
    <installedfile>/d/wallpapers/F/extra.png</installedfile>
    <installedfile>/d/wallpapers/F/metadata.json</installedfile>
    <id>2</id>
  </stuff>
  <stuff category="299">
    <name>F again</name>
    <version>0.9</version>
    <installedfile>/d/wallpapers/F/*</installedfile>
    <id>3</id>
  </stuff>
  <stuff category="299">
    <name>F after an empty line</name>
    <installedfile></installedfile>
    <installedfile>/d/wallpapers/F/*</installedfile>
    <id>5</id>
  </stuff>
  <stuff category="299">
    <name>Mixed</name>
    <installedfile>/d/wallpapers/F</installedfile>
    <installedfile>/d/wallpapers/H/*</installedfile>
    <id>4</id>
  </stuff>
  <stuff category="299">
    <name>Mixed later</name>
    <installedfile>/d/wallpapers/K/*</installedfile>
    <installedfile>/d/wallpapers/F</installedfile>
    <id>6</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let install_dirs = wallpaper_dirs();
        let mut fields = update_fields(Path::new("/d/wallpapers/F"));
        fields.component_type = ComponentType::Wallpaper;
        fields.install_dirs = &install_dirs;

        let out = update_entry(xml, &fields).unwrap().unwrap();

        assert_eq!(
            out,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Foreign</name>
    <installedfile>/d/wallpapers/G/metadata.json</installedfile>
    <id>1</id>
  </stuff>
  <stuff category="299">
    <name>F</name>
    <version>2.0</version>
    <installedfile>/d/wallpapers/F/*</installedfile>
    <installedfile>/d/wallpapers/F/extra.png</installedfile>
    <id>777</id>
  </stuff>
  <stuff category="299">
    <name>Mixed</name>
    <installedfile>/d/wallpapers/F</installedfile>
    <installedfile>/d/wallpapers/H/*</installedfile>
    <id>4</id>
  </stuff>
  <stuff category="299">
    <name>Mixed later</name>
    <installedfile>/d/wallpapers/K/*</installedfile>
    <id>6</id>
  </stuff>
</hotnewstuffregistry>
"#
        );
    }

    /// An entry recording two installs answers no update of the one its first
    /// line does not name: neither writer rewrites it, so the update appends
    /// its own record and drops the later line.
    #[test]
    fn a_two_install_entry_is_no_target_for_the_install_its_first_line_does_not_name() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="285">
    <name>Other</name>
    <version>1.0</version>
    <installedfile>/d/plasma/plasmoids/A/metadata.json</installedfile>
    <installedfile>/d/plasma/plasmoids/B/metadata.json</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#;
        let dirs = utils::InstallDirs::system(ComponentType::PlasmaWidget, &[PathBuf::from("/d")]);
        let mut fields = update_fields(Path::new("/d/plasma/plasmoids/B"));
        fields.component_type = ComponentType::PlasmaWidget;
        fields.install_dirs = &dirs;

        assert_eq!(
            update_entry(xml, &fields).unwrap(),
            None,
            "a writer rewrote an entry naming another install first"
        );
    }

    #[test]
    fn update_keeps_untouched_entries_byte_for_byte() {
        let foreign = "  <stuff category=\"112\">\n    <name>Other &amp; More</name>\n    <installedfile>/home/u/other/Other.colors</installedfile>\n    <id>111</id>\n  </stuff>\n";
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE khotnewstuff3>\n<hotnewstuffregistry>\n{foreign}  <stuff category=\"112\">\n    <name>Target</name>\n    <version>1.0</version>\n    <installedfile>/home/u/target/Target.colors</installedfile>\n    <id>222</id>\n  </stuff>\n</hotnewstuffregistry>\n"
        );

        let out = update_entry(
            &xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        assert!(
            out.contains(foreign),
            "untouched entry not preserved:\n{out}"
        );
    }

    #[test]
    fn add_entry_treats_an_empty_or_whitespace_registry_as_fresh() {
        for blank in ["", "   ", "\n\t \n"] {
            let out = add_entry(blank, &new_entry(Path::new("/tmp/a"))).unwrap();

            assert!(
                out.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"),
                "{blank:?} -> {out:?}"
            );
            let parsed = parse_raw_entries(&out).unwrap();
            assert_eq!(parsed.len(), 1, "{blank:?} -> {out}");
            assert_eq!(parsed[0].name, "Fake & Caf<é>");
        }
    }

    #[test]
    fn cdata_content_is_read_as_text() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name><![CDATA[Fake & Caf<é>]]></name>
    <installedfile><![CDATA[/home/u/my&dir/f/metadata.json]]></installedfile>
    <id>7</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let entries = parse_raw_entries(xml).unwrap();

        assert_eq!(entries[0].name, "Fake & Caf<é>");
        assert_eq!(
            entries[0].installed_files,
            vec!["/home/u/my&dir/f/metadata.json"]
        );
    }

    #[test]
    fn update_rewrites_a_self_closing_field() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Target</name>
    <version/>
    <installedfile>/home/u/target/Target.colors</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let out = update_entry(
            xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        assert!(out.contains("<version>2.0</version>"), "{out}");
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed[0].version, "2.0");
    }

    #[test]
    fn update_rewrites_a_field_holding_nested_markup() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Target</name>
    <version><b>1.0</b></version>
    <installedfile>/home/u/target/Target.colors</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#;

        let out = update_entry(
            xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        assert!(out.contains("<version>2.0</version>"), "{out}");
        assert!(!out.contains("<b>"), "{out}");
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed[0].version, "2.0");
    }

    #[test]
    fn add_entry_inserts_before_the_root_element_found_by_the_parser() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<hotnewstuffregistry>\n  <stuff category=\"112\">\n    <name>Foreign</name>\n    <installedfile>/home/u/foreign/metadata.json</installedfile>\n    <id>1</id>\n  </stuff>\n</hotnewstuffregistry>\n<!-- a note mentioning </hotnewstuffregistry> -->\n";

        let out = add_entry(xml, &new_entry(Path::new("/tmp/a"))).unwrap();

        assert!(
            out.contains("<!-- a note mentioning </hotnewstuffregistry> -->"),
            "{out}"
        );
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 2, "{out}");
        assert_eq!(parsed[1].name, "Fake & Caf<é>");
    }

    #[test]
    fn add_entry_writes_a_full_document_for_a_self_closing_root() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<hotnewstuffregistry/>\n";

        let out = add_entry(xml, &new_entry(Path::new("/tmp/a"))).unwrap();

        assert!(
            out.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"),
            "{out}"
        );
        assert!(out.contains("<hotnewstuffregistry>"), "{out}");
        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed.len(), 1, "{out}");
        assert_eq!(parsed[0].name, "Fake & Caf<é>");
    }

    #[test]
    fn a_registry_holding_only_a_byte_order_mark_is_fresh() {
        for blank in ["\u{feff}", "\u{feff}\n", "\u{feff} \n\t"] {
            assert!(
                parse_raw_entries(blank).unwrap().is_empty(),
                "{blank:?} parsed as a registry with entries"
            );
            let out = add_entry(blank, &new_entry(Path::new("/tmp/a"))).unwrap();
            assert!(
                out.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"),
                "{blank:?} -> {out:?}"
            );
            assert_eq!(
                parse_raw_entries(&out).unwrap().len(),
                1,
                "{blank:?} -> {out}"
            );
        }
    }

    #[test]
    fn update_leaves_a_root_level_element_outside_the_entry_alone() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Target</name>
    <version>1.0</version>
    <installedfile>/home/u/target/Target.colors</installedfile>
    <id>222</id>
  </stuff>
  <version>9.9</version>
  <status>foreign</status>
</hotnewstuffregistry>
"#;

        let out = update_entry(
            xml,
            &update_fields(Path::new("/home/u/target/Target.colors")),
        )
        .unwrap()
        .unwrap();

        let parsed = parse_raw_entries(&out).unwrap();
        assert_eq!(parsed[0].version, "2.0", "{out}");
        assert!(
            out.contains("<version>9.9</version>"),
            "the root-level element was rewritten:\n{out}"
        );
        assert!(
            out.contains("<status>foreign</status>"),
            "the root-level element was rewritten:\n{out}"
        );
    }

    #[test]
    fn text_without_the_root_element_is_a_parse_error() {
        let err = parse_registry_entries("not a registry\n").unwrap_err();
        assert!(matches!(err, Error::Parse { .. }), "{err}");

        let err = parse_registry_entries("\0\0\0").unwrap_err();
        assert!(matches!(err, Error::Parse { .. }), "{err}");

        assert!(parse_raw_entries("").unwrap().is_empty());
        assert!(parse_raw_entries("  \n").unwrap().is_empty());
    }
}
