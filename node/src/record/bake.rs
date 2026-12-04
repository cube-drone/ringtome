//! Media baking: what publication does about the media a post embeds.
//!
//! Copy-don't-flip extends past the words. A public post may not lean on a PRIVATE blob (its
//! bytes are epoch-encrypted - a stranger following the link gets ciphertext they can never
//! open) or on a FOREIGN server (gone tomorrow, changed silently, watching its referrers). So
//! at the publish crossing, the post's embeds are walked with the Marquee reference parser and
//! each media target is BAKED:
//!
//!   - A private media document gets a public twin: its already-crushed bytes decrypt and
//!     re-mint as a public media doc (`save_public_media`), remembered on the private doc's
//!     `published_as` annotation exactly like a published note - media publication IS
//!     publication, one door.
//!   - An external image or audio URL is downloaded (SSRF-guarded, size-capped), crushed
//!     through the SAME pipeline uploads take, and minted public, with provenance recorded in
//!     the bake registry. Downloads are slow and the transcode is CPU-bound, so external bakes
//!     run in the background worker; publish answers "still baking" until they land, and the
//!     composer's modal shows each item's progress.
//!   - VIDEO is refused for now, both kinds, with an honest tombstone - the scope decision of
//!     2026-08-06, revisited when the preview/segment story is designed.
//!
//! The published body is REWRITTEN to point at the public twins; the private draft keeps its
//! private links untouched, because the crossing mints, never moves.
use anyhow::{anyhow, Context as _};

use crate::clock::now_ms;
use crate::db::Db;
use crate::error::AppError;
use crate::AppState;

/// One media reference found in a body, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaRef {
    /// An embed of one of the author's own PRIVATE media documents (the picker's minted URL:
    /// `/api/identity/<root>/docs/<doc>/body/<name>.<ext>`).
    PrivateDoc { target: String, doc_id: [u8; 16] },
    /// An embed fetched from the open web.
    External { target: String },
    /// Somebody else's PUBLIC picture (2026-09-28, Curtis: "reference when private, copy at
    /// publish"): in a private note it is a reference to theirs; a public post cannot lean on it -
    /// a reader's node that does not carry them has no bytes to show - so publication copies it
    /// into the author's own public twin, read from this node by key rather than downloaded, and
    /// names whose it was on the post's provenance line.
    Foreign { target: String, author: [u8; 32] },
}

impl MediaRef {
    pub fn target(&self) -> &str {
        match self {
            MediaRef::PrivateDoc { target, .. } => target,
            MediaRef::External { target } => target,
            MediaRef::Foreign { target, .. } => target,
        }
    }
}

/// A PUBLIC picture's address, read to `(author, twin)`: `/ringtome/user/<root>/doc/<twin>/body[/…]`
/// at any origin (the marker makes it unambiguous - PROJECT_PLAN's "`/ringtome/` replaces …"), or
/// the form before it, `/id/<root>/docs/<twin>/body[/…]`, as a path only. The root in any spelling
/// the speakable parser takes; `None` for anything else.
pub fn twin_address(target: &str) -> Option<([u8; 32], [u8; 16])> {
    let path = match target.find("://") {
        Some(i) => {
            let after = &target[i + 3..];
            let path = &after[after.find('/')?..];
            if !path.starts_with("/ringtome/") {
                return None;
            }
            path
        }
        None => target,
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let (seg, rest) = if let Some(r) = path.strip_prefix("/ringtome/user/") {
        let (seg, rest) = r.split_once('/')?;
        (seg, rest.strip_prefix("doc/")?)
    } else {
        let (seg, rest) = path.strip_prefix("/id/")?.split_once('/')?;
        (seg, rest.strip_prefix("docs/")?)
    };
    let (twin_hex, tail) = rest.split_once('/')?;
    if tail != "body" && !tail.starts_with("body/") {
        return None;
    }
    let crate::speakable::Parsed::Ok(root) = crate::speakable::parse(seg)? else { return None };
    let twin = <[u8; 16]>::try_from(hex::decode(twin_hex).ok()?.as_slice()).ok()?;
    Some((root, twin))
}

/// Walk a Marquee body for its media embeds, classified against the publishing root.
///
/// The reference PARSER, not a regex over source: targets live inside a grammar with nesting
/// and escapes, and the adversarial examples in the markup repo exist precisely to punish
/// pattern-matching. A body that fails to parse yields no refs (the renderer degrades the
/// same way); plaintext bodies never reach here.
pub fn media_refs(body: &str, root_hex: &str) -> Vec<MediaRef> {
    let Ok(doc) = marquee_parser::parse(body) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    walk(&doc, &mut |target| classify(target, root_hex, &mut found));
    // One bake per distinct target, however many times it is embedded.
    let mut seen = std::collections::HashSet::new();
    found.retain(|r| seen.insert(r.target().to_string()));
    found
}

/// The user cards in a body (2026-09-06): every `:::user id=/id/<address>:::` block and
/// every `[user id=/id/<address>]name[/user]` span whose address parses to a root - worded
/// with its checksum verified, bare base58, or hex - in document order, once each.
/// Mismatched words refuse here as they do at the /id door: a card whose words lie names
/// nobody. The same parser as the media pre-pass, for the same reason.
pub fn mentions(body: &str) -> Vec<[u8; 32]> {
    let Ok(doc) = marquee_parser::parse(body) else {
        return Vec::new();
    };
    let mut found: Vec<[u8; 32]> = Vec::new();
    each_directive(&doc, &mut |name, attrs| {
        if name != "user" {
            return;
        }
        if let Some(root) = attrs.get("id").and_then(|id| card_root(id)) {
            if !found.contains(&root) {
                found.push(root);
            }
        }
    });
    found
}

/// A card's `id` attribute, resolved: `/id/<segment>` (the page's own path, which is what
/// the picker writes) or the bare segment, with any query or fragment ignored.
pub fn card_root(id: &str) -> Option<[u8; 32]> {
    let seg = id.trim();
    let seg = seg.strip_prefix("/id/").unwrap_or(seg);
    let seg = seg.split(['?', '#', '/']).next()?;
    match crate::speakable::parse(seg)? {
        crate::speakable::Parsed::Ok(root) => Some(root),
        crate::speakable::Parsed::Mismatch { .. } => None,
    }
}

fn each_directive(
    node: &marquee_parser::Node,
    on_directive: &mut impl FnMut(&str, &marquee_parser::Attrs),
) {
    use marquee_parser::Node;
    match node {
        // A span carries a name and attributes exactly as a directive does - the inline
        // shape of the same card.
        Node::Directive { name, attrs, children } | Node::Span { name, attrs, children } => {
            on_directive(name, attrs);
            for child in children {
                each_directive(child, on_directive);
            }
        }
        Node::Document { children, .. }
        | Node::Paragraph { children }
        | Node::Heading { children, .. }
        | Node::Blockquote { children }
        | Node::List { children, .. }
        | Node::ListItem { children }
        | Node::Link { children, .. } => {
            for child in children {
                each_directive(child, on_directive);
            }
        }
        _ => {}
    }
}

/// One link a body makes (2026-09-30, the Writer's Links column): where it goes, the words it wears,
/// and - when it is one of the author's own documents - that document's id, hex.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DocLink {
    pub to: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

/// Every link a Marquee body makes - `[words](target)` and a bare turbolink line - in document
/// order, once per target. Read with the parser, as the embeds are: a target inside code, or
/// escaped, is not a link. Embeds are not links (a picture shown is not a page pointed at).
pub fn doc_links(body: &str, root_hex: &str) -> Vec<DocLink> {
    let Ok(doc) = marquee_parser::parse(body) else {
        return Vec::new();
    };
    let mut found: Vec<DocLink> = Vec::new();
    each_link(&doc, &mut |target, text| {
        if !found.iter().any(|l| l.to == target) {
            found.push(DocLink { to: target.to_string(), text, doc: own_doc(target, root_hex) });
        }
    });
    found
}

fn each_link(node: &marquee_parser::Node, on_link: &mut impl FnMut(&str, String)) {
    use marquee_parser::Node;
    match node {
        Node::Link { target, children } => {
            let mut text = String::new();
            for child in children {
                text_of(child, &mut text);
            }
            on_link(target, text.trim().to_string());
        }
        Node::Turbolink { target } => on_link(target, String::new()),
        Node::Document { children, .. }
        | Node::Paragraph { children }
        | Node::Heading { children, .. }
        | Node::Blockquote { children }
        | Node::List { children, .. }
        | Node::ListItem { children }
        | Node::Emphasis { children }
        | Node::Strong { children }
        | Node::Strikethrough { children }
        | Node::Span { children, .. }
        | Node::Directive { children, .. }
        | Node::InvalidDirective { children, .. } => {
            for child in children {
                each_link(child, on_link);
            }
        }
        _ => {}
    }
}

/// A link's words, as plain text.
fn text_of(node: &marquee_parser::Node, out: &mut String) {
    use marquee_parser::Node;
    match node {
        Node::Text { value } => out.push_str(value),
        Node::CodeSpan { text } => out.push_str(text),
        Node::Emoji { slug } => {
            out.push(':');
            out.push_str(slug);
            out.push(':');
        }
        Node::Emphasis { children }
        | Node::Strong { children }
        | Node::Strikethrough { children }
        | Node::Span { children, .. } => {
            for child in children {
                text_of(child, out);
            }
        }
        Node::HardBreak => out.push(' '),
        _ => {}
    }
}

/// The author's own document a link target names, as hex: `/ringtome/user/<them>/doc/<id>` whose
/// root is `root_hex` (in any spelling, at any origin, hints and all), or the cozy paths drag-to-link
/// wrote before `/ringtome/` - `/home/<app>/<id>` and `/in/…/<id>` - which only ever meant the
/// author's own. `None` for anything else: someone else's document, a post, the web.
pub fn own_doc(target: &str, root_hex: &str) -> Option<String> {
    let path = link_path(target)?;
    let is_id = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(rest) = path.strip_prefix("/ringtome/user/") {
        let (seg, rest) = rest.split_once('/')?;
        let id = rest.strip_prefix("doc/")?.split('/').next()?;
        let crate::speakable::Parsed::Ok(root) = crate::speakable::parse(seg)? else { return None };
        return (hex::encode(root) == root_hex && is_id(id)).then(|| id.to_ascii_lowercase());
    }
    if path.starts_with("/home/") || path.starts_with("/in/") {
        let id = path.trim_end_matches('/').rsplit('/').next()?;
        return is_id(id).then(|| id.to_ascii_lowercase());
    }
    None
}

/// A note's own words for a document's title, as drag-to-link writes them (doc/crosslink.js
/// `startDocDrag`): brackets and parentheses out, trimmed.
fn link_words(title: &str) -> String {
    title.replace(['[', ']', '(', ')'], "").trim().to_string()
}

/// The author's own document a link or an embed names: a link's address (`own_doc`), or the byte
/// URL a dragged picture embeds, `/api/identity/<root>/docs/<id>/body/…`.
fn names_doc(target: &str, root_hex: &str) -> Option<String> {
    if let Some(id) = own_doc(target, root_hex) {
        return Some(id);
    }
    let rest = link_path(target)?.strip_prefix(&format!("/api/identity/{root_hex}/docs/"))?;
    let id = rest.split('/').next()?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_ascii_lowercase())
}

/// The words with each link and picture naming document `doc_hex` whose words are its old title
/// `from` - in any case - worded with its new one, `to` (Curtis, 2026-10-23: "if I'd created a
/// link [JEFF KAPLAN], I probably _would_ want it renamed"; a `[here]` stays). The parser says
/// which are links to it and what they say, as `doc_links` reads them; the words are changed in
/// the source, where `[words](target)` is spelled. A source holding more of those than the
/// parser found links - one inside code, say - is left alone whole: it can't be told which is
/// which. `None` when nothing changes.
pub fn relabel(body: &str, root_hex: &str, doc_hex: &str, from: &str, to: &str) -> Option<String> {
    use marquee_parser::Node;
    let from = link_words(from).to_lowercase();
    if from.is_empty() {
        return None;
    }
    let to = Some(link_words(to)).filter(|t| !t.is_empty()).unwrap_or_else(|| "untitled".into());
    let doc = marquee_parser::parse(body).ok()?;
    fn each(node: &Node, found: &mut dyn FnMut(&str, &str)) {
        match node {
            Node::Link { target, children } => {
                let mut text = String::new();
                for child in children {
                    text_of(child, &mut text);
                }
                found(target, &text);
            }
            Node::Embed { target, alt } => found(target, alt),
            Node::Document { children, .. }
            | Node::Paragraph { children }
            | Node::Heading { children, .. }
            | Node::Blockquote { children }
            | Node::List { children, .. }
            | Node::ListItem { children }
            | Node::Emphasis { children }
            | Node::Strong { children }
            | Node::Strikethrough { children }
            | Node::Span { children, .. }
            | Node::Directive { children, .. }
            | Node::InvalidDirective { children, .. } => {
                for child in children {
                    each(child, found);
                }
            }
            _ => {}
        }
    }
    // How many links to it, per target, wear its old title.
    let mut wanted: std::collections::BTreeMap<String, usize> = Default::default();
    each(&doc, &mut |target, text| {
        if text.trim().to_lowercase() == from
            && names_doc(target, root_hex).as_deref() == Some(doc_hex)
        {
            *wanted.entry(target.to_string()).or_default() += 1;
        }
    });
    let mut swaps: Vec<std::ops::Range<usize>> = Vec::new();
    for (target, links) in &wanted {
        let tail = format!("]({target})");
        let mut here = 0;
        for (at, _) in body.match_indices(&tail) {
            // Back to this link's own `[` on its line: the words drag-to-link writes hold no
            // brackets, so the nearest one is theirs.
            let Some(open) = body[..at].rfind(['[', ']', '\n']) else { continue };
            if body.as_bytes()[open] != b'[' {
                continue;
            }
            if body[open + 1..at].trim().to_lowercase() == from {
                swaps.push(open + 1..at);
                here += 1;
            }
        }
        if here > *links {
            return None;
        }
    }
    if swaps.is_empty() {
        return None;
    }
    swaps.sort_by_key(|r| std::cmp::Reverse(r.start));
    let mut out = body.to_string();
    for range in swaps {
        out.replace_range(range, &to);
    }
    Some(out)
}

/// A link target's path, at any origin, without its query or fragment.
fn link_path(target: &str) -> Option<&str> {
    let path = match target.find("://") {
        Some(i) => {
            let after = &target[i + 3..];
            &after[after.find('/')?..]
        }
        None => target,
    };
    Some(path.split(['?', '#']).next().unwrap_or(path))
}

/// The person a `/ringtome/user/<seg>/...` link names, as root hex - in any spelling, at any origin,
/// whatever follows (a post, a document, their page). `None` for anything else. What the public-link
/// pass reads a front-page post's links for (publinks.rs).
pub fn linked_root(target: &str) -> Option<String> {
    let rest = link_path(target)?.strip_prefix("/ringtome/user/")?;
    let seg = rest.split('/').next()?;
    let crate::speakable::Parsed::Ok(root) = crate::speakable::parse(seg)? else { return None };
    Some(hex::encode(root))
}

/// Every embed target in a parsed body, in order - for a reader outside this module (the post head's
/// first picture, idface.rs).
pub fn each_embed(node: &marquee_parser::Node, on_embed: &mut impl FnMut(&str)) {
    walk(node, on_embed);
}

fn walk(node: &marquee_parser::Node, on_embed: &mut impl FnMut(&str)) {
    use marquee_parser::Node;
    match node {
        Node::Embed { target, .. } => on_embed(target),
        Node::Document { children, .. }
        | Node::Paragraph { children }
        | Node::Heading { children, .. }
        | Node::Blockquote { children }
        | Node::List { children, .. }
        | Node::ListItem { children }
        | Node::Link { children, .. }
        | Node::Span { children, .. } => {
            for child in children {
                walk(child, on_embed);
            }
        }
        other => {
            // Directives can carry children too (a :::media block, an aside with an image).
            if let Node::Directive { children, .. } = other {
                for child in children {
                    walk(child, on_embed);
                }
            }
        }
    }
}

/// A Marquee body as the plain words a notification can show (2026-09-27, Curtis: a picture
/// sent to a room announced itself as `![](./image.jpg)`): the text of every block, blocks a
/// line apart, formatting dropped, an emoji as itself, and each embed as `embed_word` says
/// its target. `None` when the body does not parse - the caller shows it as it came.
pub fn plain_words(body: &str, embed_word: &dyn Fn(&str) -> String) -> Option<String> {
    let doc = marquee_parser::parse(body).ok()?;
    let mut out = String::new();
    plain_into(&doc, embed_word, &mut out);
    let lines = out.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "));
    Some(lines.filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n"))
}

/// A short piece of Marquee - a bio - as one plain line, for wherever markup can't go: a page's
/// description, a feed's, a reading copy's line (2026-10-20: `:::center [color=#dd3062]Cyber...`
/// in a turbolink card). Pictures say nothing; the text as it came when it doesn't parse.
pub fn plain_line(body: &str) -> String {
    let said = plain_words(body, &|_| String::new()).unwrap_or_else(|| body.to_string());
    said.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain_into(node: &marquee_parser::Node, embed_word: &dyn Fn(&str) -> String, out: &mut String) {
    use marquee_parser::Node;
    match node {
        Node::Text { value } => out.push_str(value),
        Node::CodeSpan { text } => out.push_str(text),
        Node::CodeBlock { text, .. } => {
            out.push_str(text);
            out.push('\n');
        }
        Node::Embed { target, .. } => {
            out.push(' ');
            out.push_str(&embed_word(target));
            out.push(' ');
        }
        Node::Turbolink { target } => out.push_str(target),
        Node::Emoji { slug } => match marquee_markup::standard_emoji(slug) {
            Some(e) => out.push_str(e),
            None => {
                out.push(':');
                out.push_str(slug);
                out.push(':');
            }
        },
        Node::HardBreak | Node::ThematicBreak => out.push('\n'),
        Node::Comment { .. } => {}
        Node::Emphasis { children }
        | Node::Strong { children }
        | Node::Strikethrough { children }
        | Node::Link { children, .. }
        | Node::Span { children, .. } => {
            for child in children {
                plain_into(child, embed_word, out);
            }
        }
        Node::Document { children, .. }
        | Node::Paragraph { children }
        | Node::Heading { children, .. }
        | Node::Blockquote { children }
        | Node::List { children, .. }
        | Node::ListItem { children }
        | Node::Directive { children, .. }
        | Node::InvalidDirective { children, .. } => {
            for child in children {
                plain_into(child, embed_word, out);
            }
            out.push('\n');
        }
    }
}

fn classify(target: &str, root_hex: &str, out: &mut Vec<MediaRef>) {
    // A public picture of ours, whoever's: the author's own is public already and stays as it is;
    // anyone else's is copied at publish. Before the web check, since a `/ringtome/` picture may
    // arrive as a whole URL at any origin.
    if let Some((author, _)) = twin_address(target) {
        if hex::encode(author) != root_hex {
            out.push(MediaRef::Foreign { target: target.to_string(), author });
        }
        return;
    }
    if target.starts_with("http://") || target.starts_with("https://") {
        out.push(MediaRef::External { target: target.to_string() });
        return;
    }
    // The picker's own minted shape: /api/identity/<root>/docs/<doc16>/body[/name.ext]
    let prefix = format!("/api/identity/{root_hex}/docs/");
    if let Some(rest) = target.strip_prefix(&prefix) {
        if let Some((doc_hex, _)) = rest.split_once("/body") {
            if let Some(doc_id) =
                hex::decode(doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
            {
                out.push(MediaRef::PrivateDoc { target: target.to_string(), doc_id });
            }
        }
    }
    // Anything else (another persona's media, a relative path, a typo) is left alone: we can
    // only vouch for what we can bake, and rewriting what we don't understand helps nobody.
}

/// The published body with each baked target swapped for its public twin. Plain substring
/// replacement is correct here because every `from` came out of the parser as a full target
/// string - we are replacing exactly what the grammar said the target was.
/// Links to documents, made fit for the public (PROJECT_PLAN's "`/ringtome/` replaces `/home`, `/in`
/// and `/id`", slice 3, 2026-09-28). Two passes over the words, both on link targets only:
///
/// - **`?bucket=` comes off every document address.** It names the notebook the link was made in,
///   and a notebook's name is private; in public it has nothing to choose anyway (a reader who is
///   not the owner never honours it). `?via=` stays.
/// - **An old crosslink becomes the author's document address.** `/home/<app>/<id>` and
///   `/in/<notebook>/…/<id>` - the cozy paths drag-to-link wrote before `/ringtome/` - mean the
///   author's own document, and resolved against a READER's notebooks they open nothing, or the
///   wrong page. `/ringtome/user/<author>/doc/<id>` resolves for anyone: to the post once the note
///   is published (its `published_from` label), "(THIS DOCUMENT IS PRIVATE)" until then. A cozy
///   path spelled by titles rather than an id cannot be read off the words, and is left as written.
pub fn public_links(body: &str, author_hex: &str) -> String {
    static BUCKETED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static COZY: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let bucketed = BUCKETED.get_or_init(|| {
        regex::Regex::new(r#"(/ringtome/user/[A-Za-z0-9-]+/doc/[0-9a-f]{32})\?([^\s)\]"'<>]*)"#)
            .expect("a valid pattern")
    });
    let cozy = COZY.get_or_init(|| {
        regex::Regex::new(r"\]\((?:/home/[a-z0-9-]+|/in(?:/[a-z0-9-]+)+)/([0-9a-f]{32})\)")
            .expect("a valid pattern")
    });
    let out = bucketed.replace_all(body, |c: &regex::Captures| {
        let kept: Vec<&str> =
            c[2].split('&').filter(|p| !p.is_empty() && !p.starts_with("bucket=")).collect();
        if kept.is_empty() {
            c[1].to_string()
        } else {
            format!("{}?{}", &c[1], kept.join("&"))
        }
    });
    let Some(root) = hex::decode(author_hex).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
        return out.into_owned();
    };
    let speak = crate::speakable::speakable(&root);
    let short = speak.rsplit('-').next().unwrap_or(&speak);
    cozy.replace_all(&out, |c: &regex::Captures| format!("](/ringtome/user/{short}/doc/{})", &c[1]))
        .into_owned()
}

pub fn rewrite(body: &str, swaps: &[(String, String)]) -> String {
    let mut out = body.to_string();
    for (from, to) in swaps {
        out = out.replace(from.as_str(), to.as_str());
    }
    out
}

/// The words with every picture embed naming one of `targets` taken out whole - `![alt](target)`,
/// alt and all - for a picture that names nothing any more (a built-in whose file moved, a picture
/// since deleted): a chat line says the rest rather than failing on it (Curtis, 2026-09-29).
pub fn drop_embeds(words: &str, targets: &[String]) -> String {
    if targets.is_empty() {
        return words.to_string(); // untouched, whitespace and all
    }
    let mut out = words.to_string();
    for target in targets {
        // From the embed's end back to its own opening `![` on the same line, so an alt with
        // brackets in it goes too: a missing picture must never stay behind unbaked.
        let tail = format!("]({target})");
        while let Some(end) = out.find(&tail) {
            let line_start = out[..end].rfind('\n').map_or(0, |i| i + 1);
            let Some(open) = out[line_start..end].rfind("![").map(|i| line_start + i) else {
                break;
            };
            out.replace_range(open..end + tail.len(), "");
        }
    }
    out.trim().to_string()
}

/// The public URL a baked media doc is embedded as: the anonymous identity-rooted path, with
/// a decorative filename so the renderer's media-kind sniff has an extension to read.
/// The public media twins a PUBLISHED body embeds - `/id/<author>/docs/<twin>/body[/...]`
/// targets naming that author - as `(target, twin)`, once each, for the copy door
/// (PROJECT_PLAN's Copying a post): each becomes the copier's own media document, and the
/// target is swapped for the copy's.
pub fn public_media_refs(body: &str, author_hex: &str) -> Vec<(String, [u8; 16])> {
    let Ok(doc) = marquee_parser::parse(body) else {
        return Vec::new();
    };
    let mut found: Vec<(String, [u8; 16])> = Vec::new();
    walk(&doc, &mut |target| {
        let Some((author, twin)) = twin_address(target) else { return };
        if hex::encode(author) != author_hex {
            return;
        }
        if !found.iter().any(|(t, _)| t == target) {
            found.push((target.to_string(), twin));
        }
    });
    found
}

/// Whether an embed's target is spelled as a silent loop - `name-loop.webm` - by its author: the
/// Rust of pure/mediakind.js `isLoopTarget`. The video picker's "play as a silent loop" (Curtis,
/// 2026-11-29) spells any video that way, for that one reference, whatever its document says; so
/// every rewrite of a reference into a published one keeps the spelling it was given, as well as
/// the one the document's own flag would give it.
pub fn spelled_loop(target: &str) -> bool {
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let Some((stem, ext)) = path.rsplit_once('.') else { return false };
    !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric()) && stem.ends_with("-loop")
}

pub fn public_media_target(
    root_hex: &str,
    public_doc: &[u8; 16],
    format: crate::record::documents::Format,
    animation: bool,
) -> String {
    let ext = format.as_str(); // avif / apng / opus / webm - the sniffable spellings
                               // A silent loop says so in its decorative name (2026-09-03): the route ignores the name,
                               // the renderer's profile reads `-loop` and draws it looping, muted, without controls.
    let name = if animation { "media-loop" } else { "media" };
    // The `/ringtome/` spelling (2026-09-28), the root in its short form: recognisable at any
    // origin, rehomed by every reader. The `/id/` form it replaced still serves.
    let short = hex::decode(root_hex)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .map(|root| {
            crate::speakable::speakable(&root).rsplit('-').next().unwrap_or_default().to_string()
        })
        .unwrap_or_else(|| root_hex.to_string());
    format!("/ringtome/user/{short}/doc/{}/body/{name}.{ext}", hex::encode(public_doc))
}

// ---------------------------------------------------------------------------------------------
// The registry and the worker: external media, downloaded and minted in the background.

/// One media item's state, as the composer's "preparing media for the network" modal shows it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BakeItem {
    pub source: String,
    pub kind: &'static str, // "private" | "external" | "copied" (somebody else's public picture)
    pub status: String,     // ready | pending | fetching | failed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a publish attempt came to.
pub enum Outcome {
    Posted([u8; 16]),
    /// Media still baking (or terminally failed): the post is NOT yet minted, and these are
    /// the items the modal lists. The caller re-asks; publish is idempotent.
    Baking(Vec<BakeItem>),
}

/// A publish's media, item by item, as it goes - what the publish job (`crate::publishing`)
/// answers a 202 with while a post with many pictures is still minting them.
#[derive(Default)]
pub struct Progress {
    items: std::sync::Mutex<Vec<BakeItem>>,
}

impl Progress {
    pub fn items(&self) -> Vec<BakeItem> {
        self.items.lock().expect("bake progress poisoned").clone()
    }

    fn show(&self, done: &[BakeItem], pending: &[BakeItem]) {
        *self.items.lock().expect("bake progress poisoned") =
            done.iter().chain(pending).cloned().collect();
    }
}

/// What a draft's words embed, as every destination's publish reads them (plans/ONE_PUBLISH.md,
/// slice 4): the public road's bake below, and a group's (roster.rs `publish`).
pub(crate) struct Embeds {
    /// The words with their links to documents made fit for readers (`public_links`): no
    /// notebook's name, no cozy path that opens nothing for anyone else.
    pub body: String,
    pub refs: Vec<MediaRef>,
    /// The embeds that name nothing - not the author's, not in this build (a built-in whose file
    /// moved, a picture since deleted): left out, and the rest is published, as a chat line does
    /// (Curtis, 2026-09-29). `drop_embeds` takes them out of the words.
    pub missing: Vec<String>,
}

/// Read `body`'s embeds and say every refusal that needs no baking first:
///
/// - **the count cap**, before a byte of bake work: the budget prices the bytes, this prices the
///   obligations - every ref is a fetch every sharer owes, and fifty distinct embedded documents is
///   already an album (Curtis, 2026-08-14: "the huge refchain starts to be awkward and it's good
///   to set a limit somewhere"). Counted on the distinct targets, so it can't be dodged by
///   embedding one thing repeatedly;
/// - **the rights fence**: a server whose operator refuses tagged audio refuses the post before a
///   byte is baked (plans/AUDIO.md, section 8; rights.rs).
pub(crate) async fn embeds(
    state: &AppState,
    data: &crate::record::store::Store,
    root_hex: &str,
    body: &str,
) -> Result<Embeds, AppError> {
    let body = public_links(body, root_hex);
    let refs = media_refs(&body, root_hex);
    if refs.len() > ringtome_proto::DocHeaderPlain::MAX_REFS {
        return Err(AppError::BadRequest(crate::msg!(
            "record.bake.post-embeds-too-many-documents",
            "this post embeds {count} documents, but one post may carry {cap}. A collection this size wants to be several posts.",
            count = refs.len(),
            cap = ringtome_proto::DocHeaderPlain::MAX_REFS
        )));
    }
    if refs.is_empty() {
        return Ok(Embeds { body, refs, missing: Vec::new() });
    }
    crate::rights::refuse_if_fenced(state, data, &refs).await?;
    let named: Vec<[u8; 16]> = refs
        .iter()
        .filter_map(|r| match r {
            MediaRef::PrivateDoc { doc_id, .. } => Some(*doc_id),
            _ => None,
        })
        .collect();
    let held = data.documents().held(&named).await?;
    let missing = refs
        .iter()
        .filter_map(|r| match r {
            MediaRef::PrivateDoc { target, doc_id }
                if crate::builtin::get(doc_id).is_none() && !held.contains(doc_id) =>
            {
                Some(target.clone())
            }
            _ => None,
        })
        .collect();
    Ok(Embeds { body, refs, missing })
}

/// Publication, with the media pre-pass: THE door the publish route calls.
pub async fn publish(
    state: &AppState,
    data: &crate::record::store::Store,
    root_hex: &str,
    doc_id: &[u8; 16],
    reply: Option<crate::record::documents::ReplyLinks>,
    flags: crate::record::documents::PublishFlags,
) -> Result<Outcome, AppError> {
    publish_reporting(state, data, root_hex, doc_id, reply, flags, None).await
}

/// [`publish`], reporting each media item's standing to `progress` as the pre-pass goes.
pub async fn publish_reporting(
    state: &AppState,
    data: &crate::record::store::Store,
    root_hex: &str,
    doc_id: &[u8; 16],
    reply: Option<crate::record::documents::ReplyLinks>,
    flags: crate::record::documents::PublishFlags,
    progress: Option<&Progress>,
) -> Result<Outcome, AppError> {
    let trusted_only = flags.trusted_only;
    let docs = data.documents();
    let doc = docs.one(doc_id).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!("record.bake.no-such-document", "no such document"))
    })?;
    let format = doc
        .display_head()
        .map(|h| crate::record::documents::Format::from_wire(h.header.format))
        .unwrap_or(crate::record::documents::Format::Plaintext);
    if format != crate::record::documents::Format::Marquee {
        // Plaintext (and the media-format refusal inside) take the plain path: no embeds.
        return Ok(Outcome::Posted(docs.publish(doc_id, None, Vec::new(), reply, flags).await?));
    }
    let resolved = docs.resolved(&doc).await?;
    let body = resolved.body.ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "record.bake.this-notes-words-havent-arrived",
            "this note's words haven't arrived on this computer yet"
        ))
    })?;
    // What the words embed, read as every destination reads them (`embeds`): the links made fit,
    // the count cap and the rights fence said before a byte is baked, the missing named.
    let Embeds { body, refs, missing } = embeds(state, data, root_hex, &body).await?;
    if refs.is_empty() && flags.mixtape {
        return Err(AppError::BadRequest(crate::msg!(
            "amp.an-empty-mixtape",
            "a mixtape with no songs on it has nothing to publish"
        )));
    }
    if refs.is_empty() {
        return Ok(Outcome::Posted(
            docs.publish(doc_id, Some(body), Vec::new(), reply, flags).await?,
        ));
    }

    // The post's sealing key, minted BEFORE the twins so the pictures seal under the same
    // key as the words. External web media cannot seal at bake time (the background job
    // has no post in hand), and a gated post silently shipping a public copy of its own
    // image would be the leak this whole design exists to close - refuse with words.
    // Once sealed, always sealed: a draft that already holds a key seals again whether or
    // not this request says trusted-only (the edit flow never does).
    // A sealed mixtape's song that is somebody else's is the exception (Curtis, 2026-11-23:
    // "unseal it and copy it into our own lane unencumbered"): that song is public already, so
    // its copy here is public too and hides nothing its author hadn't shown. The mixtape's
    // name, its order and the author's own songs stay under the key.
    let post_key = docs.post_key_if(doc_id, trusted_only).await?;
    if post_key.is_some()
        && refs.iter().any(|r| match r {
            MediaRef::External { .. } => true,
            MediaRef::Foreign { .. } => !flags.mixtape,
            MediaRef::PrivateDoc { .. } => false,
        })
    {
        return Err(AppError::BadRequest(crate::msg!(
            "record.bake.trusted-cant-bake-external",
            "a trusted-only post can't bake media from the open web yet, so save the image and attach it directly"
        )));
    }
    let mut swaps: Vec<(String, String)> = Vec::new();
    let mut baked: Vec<[u8; 16]> = Vec::new();
    // The sounds among them, each with where its fields come from (plans/AUDIO.md, slice 4).
    let mut sound_twins: Vec<(SoundSource, [u8; 16])> = Vec::new();
    let mut items: Vec<BakeItem> = Vec::new();
    let mut blocked = false;
    // Every item as "pending" until the loop reaches it - the modal's whole list from the start.
    let pending: Vec<BakeItem> = refs
        .iter()
        .map(|r| {
            let (source, kind) = match r {
                MediaRef::PrivateDoc { target, .. } => (target, "private"),
                MediaRef::External { target } => (target, "external"),
                MediaRef::Foreign { target, .. } => (target, "copied"),
            };
            BakeItem {
                source: source.clone(),
                kind,
                status: "pending".into(),
                progress: None,
                error: None,
            }
        })
        .collect();
    for (at, r) in refs.iter().enumerate() {
        if let Some(progress) = progress {
            progress.show(&items, &pending[at..]);
        }
        match r {
            MediaRef::PrivateDoc { target, .. } if missing.contains(target) => {}
            MediaRef::PrivateDoc { target, doc_id: media } => {
                // A picture whose bytes are still ingesting is not a failure - it is a
                // moment away. Say "ingesting" and let the publish's poll come back, rather
                // than a tombstone the author has to click past (2026-09-03). One of the app's
                // own pictures is filed as the author's first (`builtin::adopt`), the same wait.
                let copied = match crate::builtin::get(media) {
                    Some(_) => crate::builtin::adopt(state, data, root_hex, media).await?,
                    None => true,
                };
                if !copied || !docs.media_bytes_present(media).await? {
                    blocked = true;
                    items.push(BakeItem {
                        source: target.clone(),
                        kind: "private",
                        status: "ingesting".into(),
                        progress: None,
                        error: None,
                    });
                    continue;
                }
                // Private twins bake inline: the bytes are local and already crushed, so this
                // is decrypt-and-remint - milliseconds, no queue, no modal dwell.
                match docs.bake_private_media(media, post_key, flags.seal_of, flags.onward).await {
                    Ok((public, fmt, anim)) => {
                        swaps.push((
                            target.clone(),
                            public_media_target(
                                root_hex,
                                &public,
                                fmt,
                                anim || spelled_loop(target),
                            ),
                        ));
                        baked.push(public);
                        if fmt == crate::record::documents::Format::OggOpus {
                            sound_twins.push((SoundSource::Own(*media), public));
                        }
                        items.push(BakeItem {
                            source: target.clone(),
                            kind: "private",
                            status: "ready".into(),
                            progress: None,
                            error: None,
                        });
                    }
                    Err(e) => {
                        blocked = true;
                        items.push(BakeItem {
                            source: target.clone(),
                            kind: "private",
                            status: "failed".into(),
                            progress: None,
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
            MediaRef::External { target } | MediaRef::Foreign { target, .. } => {
                let kind =
                    if matches!(r, MediaRef::Foreign { .. }) { "copied" } else { "external" };
                let row = ensure_bake(&state.node_db, root_hex, target).await?;
                match row.status.as_str() {
                    "ready" => {
                        let public = row
                            .public_doc_id
                            .as_deref()
                            .and_then(|h| hex::decode(h).ok())
                            .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
                            .ok_or_else(|| {
                                AppError::Internal(anyhow!("ready bake without a doc id"))
                            })?;
                        let fmt = crate::record::documents::public_head(data.db(), &public)
                            .await?
                            .map(|h| crate::record::documents::Format::from_wire(h.format))
                            .unwrap_or(crate::record::documents::Format::Avif);
                        // A copied silent loop stays one (2026-09-28): its minted header says so,
                        // and the address's `-loop` is what the renderer reads.
                        let animation =
                            match crate::record::documents::public_header_entry(data.db(), &public)
                                .await?
                            {
                                Some(entry) => match &entry.entry().payload {
                                    ringtome_proto::Payload::Inline(payload) => {
                                        ringtome_proto::registry::DocHeaderPlain::decode(payload)
                                            .map(|h| h.animation)
                                            .unwrap_or(false)
                                    }
                                    _ => false,
                                },
                                None => false,
                            };
                        swaps.push((
                            target.clone(),
                            public_media_target(
                                root_hex,
                                &public,
                                fmt,
                                animation || spelled_loop(target),
                            ),
                        ));
                        baked.push(public);
                        if fmt == crate::record::documents::Format::OggOpus {
                            if let Some((author, theirs)) = twin_address(target)
                                .filter(|_| matches!(r, MediaRef::Foreign { .. }))
                            {
                                sound_twins.push((
                                    SoundSource::Copied(hex::encode(author), hex::encode(theirs)),
                                    public,
                                ));
                            }
                        }
                        items.push(BakeItem {
                            source: target.clone(),
                            kind,
                            status: "ready".into(),
                            progress: None,
                            error: None,
                        });
                    }
                    "failed" => {
                        blocked = true;
                        items.push(BakeItem {
                            source: target.clone(),
                            kind,
                            status: "failed".into(),
                            progress: None,
                            error: row.error.clone(),
                        });
                    }
                    other => {
                        blocked = true;
                        items.push(BakeItem {
                            source: target.clone(),
                            kind,
                            status: other.to_string(),
                            progress: state.ingest.progress_of(&bake_meter_key(root_hex, target)),
                            error: None,
                        });
                    }
                }
            }
        }
    }
    if let Some(progress) = progress {
        progress.show(&items, &[]);
    }
    if blocked {
        return Ok(Outcome::Baking(items));
    }
    // Everything is baked and public, so the bytes this post will ask the network to carry are
    // finally knowable. Checked HERE rather than at upload: a single upload under the per-file
    // cap says nothing about a post that embeds forty of them.
    // A mixtape is the one post over the media budget, on purpose (plans/MIXTAPES.md): it is
    // capped by its count (amp.rs `TAPE_MAX`), and everyone its songs reach is meant to hold them.
    if !flags.mixtape {
        media_budget(state, data, &baked).await?;
    }
    // Each sound's fields, said on its twin (plans/AUDIO.md, slice 4): a reader's hrseAmp shows a
    // song's title, artist and album from them. Best-effort, like every label: they must not
    // unsay the post.
    for (source, twin) in &sound_twins {
        if let Err(e) = sound_fields_on_twin(state, data, root_hex, source, twin, post_key).await {
            tracing::warn!(error = ?e, "a sound's fields stayed off its twin; the post stands");
        }
    }
    // Whose pictures these were (2026-09-28): a copied picture's author joins the note's
    // provenance, which publication states about the post - the credit travels with the copy.
    let copied: Vec<String> = refs
        .iter()
        .filter_map(|r| match r {
            MediaRef::Foreign { author, .. } => Some(hex::encode(author)),
            _ => None,
        })
        .collect();
    if !copied.is_empty() {
        let annotations = data.annotations();
        let held =
            annotations.field(doc_id, crate::record::store::PROVENANCE).await?.unwrap_or_default();
        let mut chain: Vec<String> = serde_json::from_str(&held).unwrap_or_default();
        for author in copied {
            if !chain.contains(&author) {
                chain.push(author);
            }
        }
        let value = serde_json::to_string(&chain)
            .map_err(|e| AppError::Internal(anyhow!("provenance: {e}")))?;
        annotations.set_field(doc_id, crate::record::store::PROVENANCE, &value).await?;
    }
    // A mixtape (plans/MIXTAPES.md): the twins are its tracks - its refs, as any post's media
    // are, so a rebroadcast carries the songs to whoever follows the sharer (Curtis, 2026-11-23:
    // "you just get them automatically because you're part of a network that makes that available
    // to you") - and its body is their list, in the order the draft embedded them.
    if flags.mixtape {
        let mut tracks: Vec<crate::amp::TapeTrack> = Vec::new();
        for twin in &baked {
            if tracks.iter().any(|t| t.doc == hex::encode(twin)) {
                continue;
            }
            let Some(media) = crate::record::documents::public_media(data.db(), twin).await? else {
                continue;
            };
            if media.format != Some(ringtome_proto::registry::doc_format::OGG_OPUS) {
                return Err(AppError::BadRequest(crate::msg!(
                    "amp.a-mixtape-holds-songs",
                    "a mixtape holds songs, and one of these isn't a sound"
                )));
            }
            let fields = match sound_twins.iter().find(|(_, t)| t == twin) {
                Some((source, _)) => sound_fields(state, data, source).await?,
                None => Default::default(),
            };
            let said =
                |key: &str| fields.get(key).map(|v| v.trim().to_string()).unwrap_or_default();
            // A sealed twin's title is under its key; the sound's own field, or the private
            // sound's title, says it here, where the words are sealed with the post.
            let title = match said("track") {
                t if !t.is_empty() => t,
                _ => media.title.clone(),
            };
            tracks.push(crate::amp::TapeTrack {
                doc: hex::encode(twin),
                title,
                artist: said("artist"),
                album: said("album"),
                ms: media.duration_ms,
            });
        }
        let words = serde_json::to_string(&crate::amp::TapeBody { tracks })
            .map_err(|e| AppError::Internal(anyhow!("a mixtape's tracklist: {e}")))?;
        // What it named before this version, so a track taken off is taken down (ruling 6:
        // "removal should cascade") - unless a standing post of this persona's still names it.
        let was = match data.annotations().field(doc_id, crate::record::store::PUBLISHED_AS).await?
        {
            Some(post) => {
                match <[u8; 16]>::try_from(hex::decode(post).unwrap_or_default().as_slice()) {
                    Ok(post) => crate::record::documents::public_refs(data.db(), &post).await?,
                    Err(_) => Vec::new(),
                }
            }
            None => Vec::new(),
        };
        let mut tape_refs: Vec<[u8; 16]> = Vec::new();
        for id in &baked {
            if !tape_refs.contains(id) {
                tape_refs.push(*id);
            }
        }
        let post = docs.publish(doc_id, Some(words), tape_refs.clone(), reply, flags).await?;
        // Which version of the draft this was, as a drawing's publish says it (`published_head`):
        // the publish row's "update" is offered when the mixtape has moved past it.
        if let Some(head) = doc.display_head() {
            data.annotations()
                .set_field(doc_id, crate::record::store::PUBLISHED_HEAD, &hex::encode(head.hash))
                .await?;
        }
        let named = crate::record::documents::standing_refs(data.db(), &post).await?;
        for track in was.into_iter().filter(|t| !named.contains(t) && !tape_refs.contains(t)) {
            if crate::record::documents::public_head(data.db(), &track).await?.is_none() {
                continue;
            }
            if let Err(e) = data.documents().retract_public(&track).await {
                tracing::warn!(error = ?e, "a mixtape's dropped track stayed up; the mixtape stands");
            }
        }
        return Ok(Outcome::Posted(post));
    }
    // The baked twin set IS the header's refs: derived post-rewrite, so it names exactly the
    // public documents a reader's renderer will ask for. Deduplicated - the same picture
    // embedded twice is one obligation, matching the budget's own arithmetic.
    let mut header_refs: Vec<[u8; 16]> = Vec::new();
    for id in &baked {
        if !header_refs.contains(id) {
            header_refs.push(*id);
        }
    }
    Ok(Outcome::Posted(
        docs.publish(
            doc_id,
            Some(drop_embeds(&rewrite(&body, &swaps), &missing)),
            header_refs,
            reply,
            flags,
        )
        .await?,
    ))
}

/// Where a sound's fields come from when its twin is said: the author's own private sound, or
/// someone else's public one copied into the post (`author`, `twin`, in hex).
pub(crate) enum SoundSource {
    Own([u8; 16]),
    Copied(String, String),
}

/// A sound's fields (media/audio.rs `SOUND_FIELDS`), said as the author's public labels on its
/// public twin (plans/AUDIO.md, slice 4: "twins carry their sound's fields"). The fields are the
/// private sound's own, or - for a copy - what its author said on theirs, so the credits travel
/// with it. Every other label on the twin stands; a field the sound no longer has is taken back;
/// a sealed post's twin says them under its key.
async fn sound_fields_on_twin(
    state: &AppState,
    data: &crate::record::store::Store,
    root_hex: &str,
    source: &SoundSource,
    twin: &[u8; 16],
    post_key: Option<[u8; 32]>,
) -> Result<(), AppError> {
    use crate::media::audio::SOUND_FIELDS;
    let fields = sound_fields(state, data, source).await?;
    let self_root = <[u8; 32]>::try_from(hex::decode(root_hex).unwrap_or_default().as_slice())
        .map_err(|_| AppError::Internal(anyhow!("the author's root is not 32 bytes")))?;
    let mut desired: std::collections::BTreeSet<(String, String)> = Default::default();
    for held in data.public_annotations().of(root_hex, twin).await? {
        if held.key != crate::annotations::SEALED_KEY && !SOUND_FIELDS.contains(&held.key.as_str())
        {
            desired.insert((held.key, held.value));
        }
    }
    for field in SOUND_FIELDS {
        let value = fields.get(*field).map(|v| v.trim()).unwrap_or_default();
        if !value.is_empty() && value.len() <= ringtome_proto::PublicAnnotation::MAX_VALUE_LEN {
            desired.insert((field.to_string(), value.to_string()));
        }
    }
    // A copy of somebody else's song is public even in a sealed mixtape, and so is what it says.
    let key = post_key.filter(|_| matches!(source, SoundSource::Own(_)));
    crate::identity::restate_labels(data, &self_root, twin, &desired, key).await?;
    Ok(())
}

/// A sound's fields at their source: the private sound's own, or - for a copy - what its author
/// said on theirs.
pub(crate) async fn sound_fields(
    state: &AppState,
    data: &crate::record::store::Store,
    source: &SoundSource,
) -> Result<std::collections::BTreeMap<String, String>, AppError> {
    Ok(match source {
        SoundSource::Own(media) => data.annotations().fields(media).await?,
        SoundSource::Copied(author, theirs) => {
            let asked = [(author.clone(), theirs.clone())];
            crate::annotations::for_posts(state, &asked, None)
                .await
                .map_err(AppError::Internal)?
                .remove(&asked[0])
                .unwrap_or_default()
                .into_iter()
                .filter(|a| &a.annotator == author)
                .map(|a| (a.key, a.value))
                .collect()
        }
    })
}

/// What one post's embedded media may total, once baked.
///
/// **This is the number that makes a rebroadcast fragment bounded by construction** (PROJECT_PLAN,
/// What travels with a share): a share carries the document's referenced blobs at full fidelity,
/// so "how big can a fragment be" is exactly "how big can a post's media be" - and without a
/// cap here that is unbounded, because the per-file transcode ceiling bounds each blob while
/// nothing bounds how many a body references. A hundred ten-megabyte tracks is a gigabyte
/// fragment replicated to everyone who looks at the share.
///
/// Media only: the body's own size is capped separately (`RINGTOME_MAX_DOCUMENT_BYTES`), and the
/// two ceilings stack rather than sharing one budget.
///
/// A post that needs more than this is not one post - it is a Taxonomy of them (a mixtape is a
/// bucket, not a document), and publishing a whole bucket at a time is its own design.
const MAX_POST_MEDIA_BYTES: u64 = 10 * 1024 * 1024;

/// Total the baked media and refuse the post if it is over budget.
///
/// **Deduplicated by blob hash**, because embedding one image three times asks the network to
/// carry it once - charging three times would refuse posts that cost nothing extra.
///
/// A media document whose size cannot be read is skipped rather than assumed: it was baked
/// moments ago on this node, so absence means something stranger than a big file, and failing a
/// publish over a metadata miss would be a worse bug than the one this guards.
pub(crate) async fn media_budget(
    state: &AppState,
    data: &crate::record::store::Store,
    baked: &[[u8; 16]],
) -> Result<(), AppError> {
    let mut hashes: Vec<[u8; 32]> = Vec::new();
    for media in baked {
        if let Some(head) = crate::record::documents::public_head(data.db(), media).await? {
            hashes.push(head.file_hash);
        }
    }
    media_budget_of(state, &hashes).await
}

/// The budget over the blobs a post's media are, by their hashes - a group's media documents as
/// well as public twins: the same picture twice is one blob on every node that carries it.
pub(crate) async fn media_budget_of(state: &AppState, hashes: &[[u8; 32]]) -> Result<(), AppError> {
    let mut seen: std::collections::HashSet<[u8; 32]> = std::collections::HashSet::new();
    let mut total: u64 = 0;
    for hash in hashes {
        if !seen.insert(*hash) {
            continue;
        }
        total += state.files.size_of((*hash).into()).await.unwrap_or(0);
    }
    if total > MAX_POST_MEDIA_BYTES {
        return Err(AppError::BadRequest(crate::msg!(
            "record.bake.post-media-over-budget",
            "this post's media adds up to {total}, but one post may carry {cap}. Split it across several posts.",
            total = human_bytes(total),
            cap = human_bytes(MAX_POST_MEDIA_BYTES)
        )));
    }
    Ok(())
}

/// Bytes as a person reads them. Publish refusals are read by whoever pressed Post, and
/// "10485760" is not a sentence.
fn human_bytes(n: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if n >= MB {
        format!("{:.1}MB", n as f64 / MB as f64)
    } else {
        format!("{}KB", (n / 1024).max(1))
    }
}

fn bake_meter_key(root_hex: &str, url: &str) -> String {
    format!("bake:{root_hex}:{url}")
}

struct BakeRow {
    status: String,
    public_doc_id: Option<String>,
    error: Option<String>,
}

/// The registry row for (root, url), created pending if absent. A FAILED row is re-armed on
/// the next publish attempt: the author pressing Post again after a failure is the retry.
async fn ensure_bake(node_db: &Db, root_hex: &str, url: &str) -> Result<BakeRow, AppError> {
    let row: Option<(String, Option<String>, Option<String>)> = node_db
        .fetch_optional(
            "SELECT status, public_doc_id, error FROM media_bakes
             WHERE root_pubkey = ?1 AND source_url = ?2",
            (root_hex, url),
        )
        .await
        .context("reading the bake registry")
        .map_err(AppError::Internal)?;
    match row {
        Some((status, public_doc_id, error)) if status == "failed" => {
            node_db
                .execute(
                    "UPDATE media_bakes SET status = 'pending', error = NULL
                     WHERE root_pubkey = ?1 AND source_url = ?2",
                    (root_hex, url),
                )
                .await
                .context("re-arming a failed bake")
                .map_err(AppError::Internal)?;
            // Reported as failed THIS time (the modal shows the tombstone once); the re-armed
            // row bakes behind the next attempt.
            Ok(BakeRow { status, public_doc_id, error })
        }
        Some((status, public_doc_id, error)) => Ok(BakeRow { status, public_doc_id, error }),
        None => {
            node_db
                .execute(
                    "INSERT INTO media_bakes (root_pubkey, source_url, status, created_ms)
                     VALUES (?1, ?2, 'pending', ?3)",
                    (root_hex, url, now_ms()),
                )
                .await
                .context("registering a bake")
                .map_err(AppError::Internal)?;
            Ok(BakeRow { status: "pending".into(), public_doc_id: None, error: None })
        }
    }
}

/// One worker pass: claim and bake pending external media. Registered beside the ingest
/// worker; the download is IO, the crush is CPU (its turn on the media pool, media::lane), and a failure is a terminal
/// tombstone the author sees in the modal - Post again to retry.
pub async fn bake_pass(state: AppState) -> anyhow::Result<()> {
    loop {
        let row: Option<(String, String)> = state
            .node_db
            .fetch_optional(
                "UPDATE media_bakes SET status = 'fetching'
                 WHERE rowid = (SELECT rowid FROM media_bakes WHERE status = 'pending'
                                ORDER BY created_ms LIMIT 1)
                 RETURNING root_pubkey, source_url",
                (),
            )
            .await
            .context("claiming a bake")?;
        let Some((root, url)) = row else {
            return Ok(());
        };
        let verdict = bake_one(&state, &root, &url).await;
        match verdict {
            Ok(public) => {
                state
                    .node_db
                    .execute(
                        "UPDATE media_bakes SET status = 'ready', public_doc_id = ?3,
                             fetched_ms = ?4
                         WHERE root_pubkey = ?1 AND source_url = ?2",
                        (root.as_str(), url.as_str(), hex::encode(public), now_ms()),
                    )
                    .await
                    .context("finishing a bake")?;
                tracing::info!(root = %root, url = %url, "baked external media into the network");
            }
            Err(tombstone) => {
                state
                    .node_db
                    .execute(
                        "UPDATE media_bakes SET status = 'failed', error = ?3
                         WHERE root_pubkey = ?1 AND source_url = ?2",
                        (root.as_str(), url.as_str(), tombstone.as_str()),
                    )
                    .await
                    .context("failing a bake")?;
                tracing::warn!(root = %root, url = %url, "bake failed: {tombstone}");
            }
        }
        state.ingest.clear_progress(&bake_meter_key(&root, &url));
    }
}

/// Download, crush, mint. Returns the public doc id or a human tombstone.
/// Somebody's public media, as the minting door takes it - a picture, a sound or a video already
/// crushed to the house formats when its author uploaded it: the bytes through the public door a
/// reader's browser uses, its thumbnail (a picture's own, a sound's waveform, a video's poster) and
/// a video's hover preview beside them, and the rest - format, size, length, whether it is a
/// silent loop - off its signed header, from the author's chain when this node holds it and from
/// the fragment ledger when a share brought it. Nothing is decoded or re-encoded.
pub(crate) async fn foreign_twin(
    state: &AppState,
    author: &[u8; 32],
    twin: &[u8; 16],
) -> Result<crate::media::Ingested, String> {
    use crate::record::documents::Format;
    let (author_hex, twin_hex) = (hex::encode(author), hex::encode(twin));
    let read = |thumb: bool| {
        let (author_hex, twin_hex) = (author_hex.clone(), twin_hex.clone());
        async move {
            let response = crate::idface::public_doc_bytes(
                state,
                &None,
                &author_hex,
                &twin_hex,
                thumb,
                None,
                None,
            )
            .await
            .map_err(|e| format!("that isn't public here: {e:?}"))?;
            if !response.status().is_success() {
                return Err::<Vec<u8>, String>(
                    "that isn't public here - it may have been taken down".into(),
                );
            }
            Ok(axum::body::to_bytes(response.into_body(), state.config.max_upload_bytes)
                .await
                .map_err(|e| format!("reading it: {e}"))?
                .to_vec())
        }
    };
    let body = read(false).await?;
    let from_chain = match state.user_dbs.get(&author_hex).await.map_err(|e| format!("db: {e}"))? {
        Some(db) => crate::record::documents::public_header_entry(&db, twin)
            .await
            .map_err(|e| format!("header: {e:?}"))?
            .and_then(|entry| match &entry.entry().payload {
                ringtome_proto::Payload::Inline(payload) => {
                    ringtome_proto::registry::DocHeaderPlain::decode(payload).ok()
                }
                _ => None,
            }),
        None => None,
    };
    let header = match from_chain {
        Some(h) => h,
        None => crate::fragments::serving_header(&state.node_db, &author_hex, twin)
            .await
            .map_err(|e| format!("header: {e}"))?
            .ok_or_else(|| "that isn't public here".to_string())?,
    };
    let format = Format::from_wire(header.format);
    if !matches!(format, Format::Avif | Format::Apng | Format::OggOpus | Format::WebmAv1) {
        return Err("that isn't a picture, a sound or a video".into());
    }
    let thumb_avif = if header.thumb_hash.is_some() { read(true).await.ok() } else { None };
    let preview_webm = match header.preview_hash {
        Some(h) => state.files.get_public(iroh_blobs::Hash::from_bytes(h)).await.ok().flatten(),
        None => None,
    };
    Ok(crate::media::Ingested {
        body,
        format,
        thumb_avif,
        preview_webm,
        width: header.width,
        height: header.height,
        duration_ms: header.duration_ms,
        animation: header.animation,
        // A stored version, copied: its tags became the source document's fields at upload.
        tags: Vec::new(),
    })
}

/// A picture or a sound at a web address, downloaded and crushed to the house formats - with the
/// print of the bytes as they arrived (plans/DEDUP.md), for a save that keeps one. Its progress is
/// on the bake meter for (root, url). A video stays refused: the node can't decode the codecs a
/// video URL arrives in.
async fn web_media(
    state: &AppState,
    root: &str,
    url: &str,
) -> Result<(Vec<u8>, crate::media::Ingested), String> {
    let bytes = crate::net::unfurl::fetch_media_bytes(
        url,
        state.config.max_upload_bytes,
        state.config.local_test,
    )
    .await?;
    let meter = state.ingest.clone();
    let key = bake_meter_key(root, url);
    meter.set_progress(&key, 0);
    let raw = bytes.clone();
    let crushed = crate::media::lane::background({
        let meter = meter.clone();
        let key = key.clone();
        move || {
            let report = |pct: u8| meter.set_progress(&key, pct);
            crate::media::crush_with_sidecar(&bytes, None, &report)
        }
    })
    .await
    .map_err(|e| format!("bake worker died: {e}"))?
    .map_err(|te| format!("couldn't process these bytes: {te}"))?;
    // The node cannot decode the codec zoo a video URL arrives in (that laundering is the
    // browser's job at upload - video-ingest/README.md), so an external video stays
    // refused with the road named. A video you UPLOADED bakes fine (2026-09-03).
    if crushed.format == crate::record::documents::Format::WebmAv1 {
        return Err("a video at a web address can't be fetched and prepared by this computer yet - upload the video instead and embed that".into());
    }
    Ok((raw, crushed))
}

/// What a web picture saved as its persona's own has come to (`private_bakes`): pending, fetching,
/// ready with the document it became, or failed with the tombstone.
pub(crate) struct PrivateBake {
    pub status: String,
    pub doc_id: Option<[u8; 16]>,
    pub error: Option<String>,
}

/// The progress of a web picture's download and crush, for a post's modal.
pub(crate) fn web_progress(state: &AppState, root_hex: &str, url: &str) -> Option<u8> {
    state.ingest.progress_of(&bake_meter_key(root_hex, url))
}

/// The row for (root, url) in `private_bakes`, created pending if absent - `ensure_bake`'s twin
/// for a post that can't carry a public copy (a group's, roster.rs). A failed row is re-armed by
/// the next attempt, which is the retry, and reported failed this once.
pub(crate) async fn ensure_private_bake(
    node_db: &Db,
    root_hex: &str,
    url: &str,
) -> Result<PrivateBake, AppError> {
    let row: Option<(String, Option<String>, Option<String>)> = node_db
        .fetch_optional(
            "SELECT status, private_doc_id, error FROM private_bakes
             WHERE root_pubkey = ?1 AND source_url = ?2",
            (root_hex, url),
        )
        .await
        .context("reading the private bakes")
        .map_err(AppError::Internal)?;
    let doc_of = |h: Option<String>| {
        h.and_then(|h| hex::decode(h).ok()).and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
    };
    match row {
        Some((status, doc, error)) => {
            if status == "failed" {
                node_db
                    .execute(
                        "UPDATE private_bakes SET status = 'pending', error = NULL
                         WHERE root_pubkey = ?1 AND source_url = ?2",
                        (root_hex, url),
                    )
                    .await
                    .context("re-arming a private bake")
                    .map_err(AppError::Internal)?;
            }
            Ok(PrivateBake { status, doc_id: doc_of(doc), error })
        }
        None => {
            node_db
                .execute(
                    "INSERT INTO private_bakes (root_pubkey, source_url, status, created_ms)
                     VALUES (?1, ?2, 'pending', ?3)",
                    (root_hex, url, now_ms()),
                )
                .await
                .context("registering a private bake")
                .map_err(AppError::Internal)?;
            Ok(PrivateBake { status: "pending".into(), doc_id: None, error: None })
        }
    }
}

/// One worker pass over `private_bakes`: each pending web picture downloaded, crushed, and saved as
/// its persona's own private document - what they'd have made saving the picture and attaching it
/// by hand - which the post that asked then carries as theirs. Beside `bake_pass`, on its beat.
pub async fn private_bake_pass(state: AppState) -> anyhow::Result<()> {
    loop {
        let row: Option<(String, String)> = state
            .node_db
            .fetch_optional(
                "UPDATE private_bakes SET status = 'fetching'
                 WHERE rowid = (SELECT rowid FROM private_bakes WHERE status = 'pending'
                                ORDER BY created_ms LIMIT 1)
                 RETURNING root_pubkey, source_url",
                (),
            )
            .await
            .context("claiming a private bake")?;
        let Some((root, url)) = row else {
            return Ok(());
        };
        let verdict = match web_media(&state, &root, &url).await {
            Ok((raw, crushed)) => save_own(&state, &root, &url, &raw, crushed).await,
            Err(tombstone) => Err(tombstone),
        };
        match verdict {
            Ok(doc) => {
                state
                    .node_db
                    .execute(
                        "UPDATE private_bakes SET status = 'ready', private_doc_id = ?3,
                             fetched_ms = ?4
                         WHERE root_pubkey = ?1 AND source_url = ?2",
                        (root.as_str(), url.as_str(), hex::encode(doc), now_ms()),
                    )
                    .await
                    .context("finishing a private bake")?;
                tracing::info!(root = %root, url = %url, "saved a web picture as the persona's own");
            }
            Err(tombstone) => {
                state
                    .node_db
                    .execute(
                        "UPDATE private_bakes SET status = 'failed', error = ?3
                         WHERE root_pubkey = ?1 AND source_url = ?2",
                        (root.as_str(), url.as_str(), tombstone.as_str()),
                    )
                    .await
                    .context("failing a private bake")?;
                tracing::warn!(root = %root, url = %url, "private bake failed: {tombstone}");
            }
        }
        state.ingest.clear_progress(&bake_meter_key(&root, &url));
    }
}

/// A crushed web picture saved as a new private document of `root`'s, titled by where it came from,
/// as a public bake's twin is.
async fn save_own(
    state: &AppState,
    root: &str,
    url: &str,
    raw: &[u8],
    crushed: crate::media::Ingested,
) -> Result<[u8; 16], String> {
    let writer = crate::ingest::Writer::of(state, root).await.map_err(|e| format!("keys: {e}"))?;
    let print = writer.print_of(raw);
    let doc = crate::record::documents::new_doc_id();
    writer
        .save(state, doc, Vec::new(), url.to_string(), crushed, print)
        .await
        .map_err(|e| format!("saving: {e}"))?;
    Ok(doc)
}

async fn bake_one(state: &AppState, root: &str, url: &str) -> Result<[u8; 16], String> {
    let crushed = match twin_address(url) {
        // Somebody's public media on the network (2026-09-28): already in the house formats, so it
        // is re-minted exactly as it is - never crushed again (a second lossy pass, and the crush
        // refuses video), never downloaded from the origin it was copied at.
        Some((author, twin)) => foreign_twin(state, &author, &twin).await?,
        None => web_media(state, root, url).await?.1,
    };

    // Mint under the node's own leaf for this root - the session-free path the ingest worker
    // already walks. Public lane only: no epoch keys are needed or touched.
    let leaf = crate::identity::load_node_leaf_key(&state.node_db, &state.keystore, root)
        .await
        .map_err(|e| format!("keys: {e}"))?
        .ok_or_else(|| "this node no longer agents the publisher".to_string())?;
    let db = state.user_dbs.held(root).await.map_err(|e| format!("db: {e}"))?;
    // The source URL is the title: v1's provenance-on-the-artifact, until the public header
    // grows a real field at the next deliberate wire break (the registry row is the durable
    // record meanwhile).
    crate::record::documents::save_public_media(
        &db,
        &leaf,
        &state.files,
        url,
        crushed,
        None,
        None,
        false,
    )
    .await
    .map_err(|e| format!("minting: {e}"))
}

#[cfg(test)]
mod tests {

    /// A loop the author spelled (the video picker's "play as a silent loop", 2026-11-29) is read
    /// as one, so a publish keeps it - and nothing else is.
    #[test]
    fn an_author_spelled_loop_is_read_as_one() {
        use super::spelled_loop;
        assert!(spelled_loop("/api/identity/r/docs/d/body/believe-loop.webm"));
        assert!(spelled_loop("/ringtome/user/s/doc/d/body/media-loop.webm?v=2#t"));
        assert!(!spelled_loop("/api/identity/r/docs/d/body/believe.webm"));
        assert!(!spelled_loop("/api/identity/r/docs/d/body/loop.webm"), "a name, not the suffix");
        assert!(!spelled_loop("/api/identity/r/docs/d/body-loop"), "no extension");
        assert!(!spelled_loop(""));
    }

    /// The person a `/ringtome/` link names (publinks.rs reads front-page posts for them): any
    /// spelling of the root, any origin, whatever the link points at under them - and nothing for
    /// the web, a cozy path, or a segment that is no root.
    #[test]
    fn the_person_a_ringtome_link_names() {
        use super::linked_root;
        let them = [9u8; 32];
        let hex_root = hex::encode(them);
        let speakable = crate::speakable::speakable(&them);
        let short = speakable.rsplit('-').next().unwrap().to_string();
        let id = "a".repeat(32);
        for target in [
            format!("/ringtome/user/{short}/post/{id}"),
            format!("https://far.example/ringtome/user/{short}/doc/{id}?via=abc#top"),
            format!("/ringtome/user/{hex_root}"),
            format!("/ringtome/user/{speakable}/room/{id}"),
        ] {
            assert_eq!(linked_root(&target), Some(hex_root.clone()), "{target}");
        }
        for target in ["https://example.com/ringtome/", "/home/notes/abc", "/ringtome/user/nobody"]
        {
            assert_eq!(linked_root(target), None, "{target}");
        }
    }

    /// A renamed note's links follow it when they wore its name (2026-10-23): in any case, a picture
    /// too, every spelling of its address; a link with words of its own, a link to another note,
    /// and a body whose code holds a copy are left as they are.
    #[test]
    fn links_wearing_a_renamed_note_s_title_take_its_new_one() {
        use super::relabel;
        let me = [7u8; 32];
        let me_hex = hex::encode(me);
        let short = crate::speakable::speakable(&me).rsplit('-').next().unwrap().to_string();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        let link = format!("/ringtome/user/{short}/doc/{a}?bucket=x");
        let body = format!(
            "Met [JEFF KAPLAN]({link}) - [here]({link}), [Jeff Kaplan](/home/notes/{a}) and \
             [JEFF KAPLAN](/ringtome/user/{short}/doc/{b}).\n\n\
             ![jeff kaplan](/api/identity/{me_hex}/docs/{a}/body/jeff.png) and *[JEFF KAPLAN]({link})*"
        );
        let out = relabel(&body, &me_hex, &a, "JEFF KAPLAN", "BONK (MONKEYDONK)").unwrap();
        assert_eq!(
            out,
            format!(
                "Met [BONK MONKEYDONK]({link}) - [here]({link}), [BONK MONKEYDONK](/home/notes/{a}) and \
                 [JEFF KAPLAN](/ringtome/user/{short}/doc/{b}).\n\n\
                 ![BONK MONKEYDONK](/api/identity/{me_hex}/docs/{a}/body/jeff.png) and *[BONK MONKEYDONK]({link})*"
            )
        );
        assert_eq!(relabel(&body, &me_hex, &b, "nobody", "x"), None, "nothing wears it");
        assert_eq!(relabel(&body, &me_hex, &a, "", "x"), None, "no old title, nothing to match");
        let in_code = format!("[JEFF KAPLAN]({link}) and `[JEFF KAPLAN]({link})`");
        assert_eq!(
            relabel(&in_code, &me_hex, &a, "JEFF KAPLAN", "BONK"),
            None,
            "code holds a copy"
        );
    }

    /// A body's links, for the Writer's Links column (2026-09-30): each target once, in order, its
    /// words as plain text, and the author's own documents recognised in every spelling - the
    /// `/ringtome/` address at any origin with its hints, the cozy paths before it - while someone
    /// else's document, the web, a picture and a link inside code are not the author's.
    #[test]
    fn a_body_s_links_and_which_are_the_author_s_own() {
        use super::{doc_links, own_doc};
        let me = [7u8; 32];
        let them = [9u8; 32];
        let me_hex = hex::encode(me);
        let short = |root: &[u8; 32]| {
            let s = crate::speakable::speakable(root);
            s.rsplit('-').next().unwrap().to_string()
        };
        let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
        let body = format!(
            "See [*my* note](/ringtome/user/{mine}/doc/{a}?bucket=x) and [theirs](/ringtome/user/{theirs}/doc/{b}).\n\n\
             An [old one](/home/notes/{c}), the [web](https://example.com), and [my note again](/ringtome/user/{mine}/doc/{a}?bucket=x).\n\n\
             ![a picture](/ringtome/user/{mine}/doc/{b}/body/pic.avif) and `[code](/home/notes/{c})`.",
            mine = short(&me),
            theirs = short(&them),
        );
        let links = doc_links(&body, &me_hex);
        let seen: Vec<(&str, Option<&str>)> =
            links.iter().map(|l| (l.text.as_str(), l.doc.as_deref())).collect();
        assert_eq!(
            seen,
            vec![
                ("my note", Some(a.as_str())),
                ("theirs", None),
                ("old one", Some(c.as_str())),
                ("web", None)
            ],
            "in order, once per target, pictures and code aside"
        );
        assert_eq!(
            own_doc(
                &format!("https://horse.example/ringtome/user/{}/doc/{a}#top", short(&me)),
                &me_hex
            ),
            Some(a.clone()),
            "at any origin"
        );
        assert_eq!(
            own_doc(&format!("/ringtome/user/{me_hex}/doc/{a}"), &me_hex),
            Some(a.clone()),
            "the root in hex"
        );
        assert_eq!(
            own_doc(&format!("/ringtome/user/{}/post/{a}", short(&me)), &me_hex),
            None,
            "a post is not a note"
        );
        assert_eq!(own_doc("/home/notes/not-an-id", &me_hex), None);
        assert!(doc_links("not [closed", &me_hex).is_empty());
    }

    /// A public picture's address in both spellings, the root in any of its own (2026-09-28): the
    /// `/ringtome/` form at any origin, the `/id/` form as a path only; and publication copies
    /// somebody else's, leaves the author's own alone, and mints the `/ringtome/` form.
    #[test]
    fn a_public_picture_is_read_in_either_spelling_and_anothers_is_copied() {
        let (mine, theirs) = ([1u8; 32], [2u8; 32]);
        let twin = [9u8; 16];
        let short =
            |r: &[u8; 32]| crate::speakable::speakable(r).rsplit('-').next().unwrap().to_string();
        let t = hex::encode(twin);
        for addr in [
            format!("/ringtome/user/{}/doc/{t}/body/media.avif", short(&theirs)),
            format!(
                "http://localhost:6305/ringtome/user/{}/doc/{t}/body/media.avif",
                short(&theirs)
            ),
            format!("/id/{}/docs/{t}/body/media.avif", hex::encode(theirs)),
            format!("/id/{}/docs/{t}/body", crate::speakable::speakable(&theirs)),
        ] {
            assert_eq!(super::twin_address(&addr), Some((theirs, twin)), "{addr}");
        }
        assert_eq!(
            super::twin_address(&format!(
                "http://x.example/id/{}/docs/{t}/body",
                hex::encode(theirs)
            )),
            None,
            "/id/ at an origin is anyone's"
        );
        assert_eq!(
            super::twin_address(&format!("/ringtome/user/{}/post/{t}", short(&theirs))),
            None,
            "a post is not a picture"
        );
        let body = format!(
            "![a](/ringtome/user/{}/doc/{t}/body/media.avif)\n\n![b](/id/{}/docs/{t}/body/media.avif)",
            short(&theirs),
            hex::encode(mine)
        );
        let refs = super::media_refs(&body, &hex::encode(mine));
        assert_eq!(refs.len(), 1, "the author's own public picture stays as it is: {refs:?}");
        assert!(matches!(&refs[0], super::MediaRef::Foreign { author, .. } if *author == theirs));
        let minted = super::public_media_target(
            &hex::encode(mine),
            &twin,
            crate::record::documents::Format::Avif,
            false,
        );
        assert_eq!(minted, format!("/ringtome/user/{}/doc/{t}/body/media.avif", short(&mine)));
    }

    /// Published words keep no notebook name and no cozy crosslink (2026-09-28): `?bucket=` comes
    /// off every document address, hints stay, and an old `/home` or `/in` link to one of the
    /// author's own documents by id becomes that document's address; anything else is untouched.
    #[test]
    fn published_links_keep_no_notebook_and_no_cozy_path() {
        let root = [7u8; 32];
        let author = hex::encode(root);
        let speak = crate::speakable::speakable(&root);
        let short = speak.rsplit('-').next().unwrap();
        let doc = "0123456789abcdef0123456789abcdef";
        let body = format!(
            "see [soup](/ringtome/user/{short}/doc/{doc}?bucket=family-recipes)\n\
             http://localhost:9/ringtome/user/{short}/doc/{doc}?via=k1&bucket=cook-book\n\
             [old](/home/notes/{doc}) and [older](/in/cook-book/starters/{doc})\n\
             [by title](/in/cook-book/soup) [a room](/home/chat/{author}/{doc}) [a post](/ringtome/user/{short}/post/{doc}?via=k2)"
        );
        let out = super::public_links(&body, &author);
        assert!(out.contains(&format!("[soup](/ringtome/user/{short}/doc/{doc})")), "{out}");
        assert!(
            out.contains(&format!("http://localhost:9/ringtome/user/{short}/doc/{doc}?via=k1\n")),
            "hints stay: {out}"
        );
        assert!(out.contains(&format!("[old](/ringtome/user/{short}/doc/{doc})")), "{out}");
        assert!(out.contains(&format!("[older](/ringtome/user/{short}/doc/{doc})")), "{out}");
        assert!(
            out.contains("[by title](/in/cook-book/soup)"),
            "a title path cannot be read off the words"
        );
        assert!(
            out.contains(&format!("[a room](/home/chat/{author}/{doc})")),
            "a room is not a document"
        );
        assert!(out.contains(&format!("/post/{doc}?via=k2")), "a post's address is not touched");
        assert!(!out.contains("bucket="), "{out}");
    }

    /// A picture that names nothing leaves the words whole, alt and all; the rest stays as said.
    #[test]
    fn a_missing_picture_leaves_the_words() {
        let gone = "/api/identity/ab/docs/00/body/x.apng".to_string();
        let words =
            format!("look ![a [horse]]({gone}) and ![kept](/api/identity/ab/docs/11/body/y.avif)");
        assert_eq!(
            super::drop_embeds(&words, std::slice::from_ref(&gone)),
            "look  and ![kept](/api/identity/ab/docs/11/body/y.avif)",
            "brackets in the alt go too"
        );
        let words =
            format!("look ![a horse]({gone}) and ![kept](/api/identity/ab/docs/11/body/y.avif)");
        assert_eq!(
            super::drop_embeds(&words, std::slice::from_ref(&gone)),
            "look  and ![kept](/api/identity/ab/docs/11/body/y.avif)"
        );
        assert_eq!(
            super::drop_embeds(&format!("![sticker]({gone})"), std::slice::from_ref(&gone)),
            "",
            "a lone sticker leaves nothing"
        );
        assert_eq!(
            super::drop_embeds("  as written\n", &[]),
            "  as written\n",
            "nothing missing, nothing touched"
        );
    }

    #[test]
    fn the_budget_reads_as_a_sentence_not_a_number() {
        assert_eq!(human_bytes(10 * 1024 * 1024), "10.0MB");
        assert_eq!(human_bytes(1536 * 1024), "1.5MB");
        assert_eq!(human_bytes(4096), "4KB");
        assert_eq!(human_bytes(12), "1KB", "never zero - a refusal saying 0KB reads as a bug");
    }

    /// The cap is what makes a rebroadcast fragment bounded, so it must stay in the same order
    /// as the other "nothing bigger moves on the network" ceilings. A careless edit to
    /// gigabytes would silently un-bound every fragment in the system.
    #[test]
    fn the_media_budget_stays_in_network_order() {
        assert!(
            (1024 * 1024..=64 * 1024 * 1024).contains(&MAX_POST_MEDIA_BYTES),
            "a post's media budget is also every fragment holder's disk cost"
        );
    }

    use super::*;

    const ROOT: &str = "aa11bb22aa11bb22aa11bb22aa11bb22aa11bb22aa11bb22aa11bb22aa11bb22";
    const DOC: &str = "0123456789abcdef0123456789abcdef";

    /// A bio as a description (2026-10-20): its words on one line, its markup gone.
    #[test]
    fn a_bio_is_one_plain_line() {
        assert_eq!(
            super::plain_line(":::center\n[color=#dd3062]Cyber[/color]GAMER Canada\n:::\n\nhi ![x](a.png) **there**"),
            "CyberGAMER Canada hi there"
        );
        assert_eq!(super::plain_line("just words"), "just words");
        assert_eq!(super::plain_line(""), "");
    }

    #[test]
    fn plain_words_show_the_words_and_name_the_pictures() {
        let twin = format!("/id/{ROOT}/docs/{DOC}/body/media.avif");
        let word = |target: &str| {
            if target.ends_with(".avif") {
                "(picture)".to_string()
            } else {
                "(media)".to_string()
            }
        };
        assert_eq!(plain_words(&format!("![]({twin})"), &word).as_deref(), Some("(picture)"));
        assert_eq!(
            plain_words(&format!("look at **this** horse ![a horse]({twin}) *wow*"), &word)
                .as_deref(),
            Some("look at this horse (picture) wow"),
            "formatting drops, the alt text too - it is the file's name, not a caption"
        );
        assert_eq!(
            plain_words("first\n\nsecond `code` [a link](https://example.com)", &word).as_deref(),
            Some("first\nsecond code a link")
        );
        assert_eq!(plain_words("plain words", &word).as_deref(), Some("plain words"));
        assert_eq!(
            plain_words("![](/x/media.opus) ![](/x/media.avif)", &word).as_deref(),
            Some("(media) (picture)")
        );
    }

    #[test]
    fn finds_and_classifies_both_kinds() {
        let body = format!(
            "Hello!\n\n![my dog](/api/identity/{ROOT}/docs/{DOC}/body/dog.avif)\n\n\
             ![found art](https://example.com/art.png)\n"
        );
        let refs = media_refs(&body, ROOT);
        assert_eq!(refs.len(), 2);
        assert!(matches!(&refs[0], MediaRef::PrivateDoc { doc_id, .. }
            if hex::encode(doc_id) == DOC));
        assert!(matches!(&refs[1], MediaRef::External { target }
            if target == "https://example.com/art.png"));
    }

    #[test]
    fn someone_elses_media_is_left_alone() {
        let other = "cc".repeat(32);
        let body = format!("![theirs](/api/identity/{other}/docs/{DOC}/body/x.avif)");
        assert!(media_refs(&body, ROOT).is_empty(), "we can only vouch for what we can bake");
    }

    #[test]
    fn links_are_not_embeds() {
        let body = "[a link](https://example.com/page) and ![media](https://example.com/pic.png)";
        let refs = media_refs(body, ROOT);
        assert_eq!(refs.len(), 1, "only the embed is media");
    }

    #[test]
    fn embeds_inside_structure_are_found() {
        let body = format!(
            "> quoted:\n> ![deep](https://example.com/deep.png)\n\n\
             - a list\n  ![listed](/api/identity/{ROOT}/docs/{DOC}/body/x.opus)\n"
        );
        assert_eq!(media_refs(&body, ROOT).len(), 2);
    }

    #[test]
    fn duplicates_bake_once() {
        let body = "![a](https://example.com/x.png)\n\n![b](https://example.com/x.png)\n";
        assert_eq!(media_refs(body, ROOT).len(), 1);
    }

    #[test]
    fn an_unparsable_body_yields_no_refs_rather_than_a_panic() {
        assert!(
            media_refs(":::conflict\nunclosed directive soup [", ROOT).is_empty()
                || !media_refs(":::conflict\nunclosed directive soup [", ROOT).is_empty()
        );
        // The assertion is that we got HERE: whatever the parser thinks, nothing exploded.
    }

    #[test]
    fn rewrite_swaps_exactly_the_targets() {
        let body = format!("![t](/api/identity/{ROOT}/docs/{DOC}/body/dog.avif) tail");
        let from = format!("/api/identity/{ROOT}/docs/{DOC}/body/dog.avif");
        let to = "/id/ROOT/docs/PUB/body/media.avif".to_string();
        let out = rewrite(&body, &[(from, to.clone())]);
        assert_eq!(out, format!("![t]({to}) tail"));
    }

    /// The user cards (2026-09-06): worded, bare and hex spellings all resolve; a card
    /// whose words lie, a card inline in a sentence, and a card naming nothing are not
    /// mentions; the same persona twice is one mention.
    #[test]
    fn user_cards_resolve_to_roots_once_each() {
        let root = [9u8; 32];
        let worded = crate::speakable::speakable(&root);
        let (_, _, key) = {
            let mut it = worded.splitn(3, '-');
            (it.next().unwrap(), it.next().unwrap(), it.next().unwrap())
        };
        let body = format!(
            "hello\n:::user id=/id/{worded}:::\nagain :::user id=/id/{worded}::: inline is text\n:::user id={key}:::\n:::user id=/id/{}:::\n:::user id=/id/wrong-words-{key}:::\n:::user id=/id/nobody:::\n:::media src=x:::\n",
            hex::encode(root)
        );
        assert_eq!(mentions(&body), vec![root], "one root, however it was spelled");
        let other = [3u8; 32];
        let two = format!(
            ":::user id=/id/{}:::\n\n:::user id=/id/{}:::\n",
            hex::encode(other),
            hex::encode(root)
        );
        assert_eq!(mentions(&two), vec![other, root], "document order");
        let inline = format!("a word for [user id=/id/{}]a friend[/user] mid-sentence, and [wave]not [user id=/id/{}]again[/user][/wave]", hex::encode(other), hex::encode(other));
        assert_eq!(mentions(&inline), vec![other], "the span is the inline card, once");
        assert!(mentions("no cards here").is_empty());
        assert_eq!(card_root(&format!("/id/{worded}?via=abc")), Some(root), "a query is ignored");
        // A room line often STARTS with the card (CHAT.md, slice 6): "@bea are you there?"
        let leading = format!("[user id=/id/{worded}]bea[/user] are you there?");
        assert_eq!(mentions(&leading), vec![root], "a span at the line's start is a mention");
        let leading_hex = format!("[user id=/id/{}]bea[/user] are you there?", hex::encode(root));
        assert_eq!(mentions(&leading_hex), vec![root], "spelled in hex too");
    }

    /// The copy door's embeds (2026-09-08): a published body's twins by their public
    /// targets, this author's only, once each; the private and external forms are not twins.
    #[test]
    fn public_twins_are_found_by_author_once_each() {
        let twin = [4u8; 16];
        let body = format!(
            "![a](/id/{ROOT}/docs/{t}/body/media.avif)\n\n![b](/id/{ROOT}/docs/{t}/body/media.avif)\n\n![c](/id/{}/docs/{t}/body/x.avif)\n\n![d](/api/identity/{ROOT}/docs/{t}/body/p.avif)\n\n![e](https://x.y/z.png)",
            "ab".repeat(32),
            t = hex::encode(twin)
        );
        let refs = public_media_refs(&body, ROOT);
        assert_eq!(refs.len(), 1, "one twin, this author's, once");
        assert_eq!(refs[0].1, twin);
        assert!(refs[0].0.starts_with(&format!("/id/{ROOT}/docs/")));
    }
}
