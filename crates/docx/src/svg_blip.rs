//! SVG pictures in DOCX packages (#1910): the `asvg:svgBlip` extension Word writes.
//!
//! `craft-docx` (pinned rev) writes an SVG media part and points `a:blip/@r:embed` straight
//! at it, and on reading it follows only that embed, so a Word file's SVG (the extension
//! beside a PNG fallback) is lost and our file has no fallback for readers without SVG.
//! The proper home for this is craft-docx; until it lands there, this wrapper rewrites the
//! package around it:
//!
//! - Writing: a blip embedding an `.svg` part gains a rasterised PNG fallback part, the
//!   embed moves to the fallback, and the SVG moves into
//!   `a:extLst/a:ext/asvg:svgBlip` exactly as Word writes it.
//! - Reading: a blip carrying `asvg:svgBlip` has its embed pointed at the SVG part, so
//!   craft-docx loads the vector data as the picture's media.
//!
//! Packages with no SVG are returned byte for byte, and any failure here falls back to the
//! unrewritten package rather than failing the save or open.

use std::collections::BTreeMap;

/// The `a:ext` URI of the SVG blip extension.
const SVG_EXT_URI: &str = "{96DAC541-7B7A-43D3-8B79-37D633B846F1}";
const SVG_NS: &str = "http://schemas.microsoft.com/office/drawing/2016/SVG/main";
const IMAGE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const MAX_ENTRIES: u64 = 10_000;
const MAX_TOTAL: u64 = 512 << 20;
const MAX_PART: u64 = 256 << 20;

type Entries = Vec<(String, Vec<u8>)>;

fn unpack(bytes: &[u8]) -> Option<Entries> {
    let mut z = craft_zip::Archive::open(bytes, craft_zip::Limits { max_entries: MAX_ENTRIES, max_total_bytes: MAX_TOTAL }).ok()?;
    let names: Vec<String> = z.names().map(|n| n.into_owned()).collect();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if name.ends_with('/') {
            continue;
        }
        out.push((name.clone(), z.read(&name, MAX_PART).ok()??));
    }
    Some(out)
}

fn pack(entries: &Entries) -> Option<Vec<u8>> {
    let mut zw = craft_zip::Writer::new();
    for (name, bytes) in entries {
        zw.add(name, bytes, craft_zip::Compression::Deflated).ok()?;
    }
    zw.finish().ok()
}

fn get<'a>(entries: &'a Entries, name: &str) -> Option<&'a [u8]> {
    entries.iter().find(|(n, _)| n == name).map(|(_, b)| b.as_slice())
}

fn get_mut<'a>(entries: &'a mut Entries, name: &str) -> Option<&'a mut Vec<u8>> {
    entries.iter_mut().find(|(n, _)| n == name).map(|(_, b)| b)
}

/// The rels part for a story part: `word/document.xml` → `word/_rels/document.xml.rels`.
fn rels_name(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// Resolve a relationship target against its source part's folder.
fn resolve(part: &str, target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let mut segs: Vec<&str> = part.rsplit_once('/').map(|(d, _)| d.split('/').collect()).unwrap_or_default();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    segs.join("/")
}

/// `Id` → resolved target part, from a rels part's XML.
fn rel_targets(part: &str, rels_xml: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for tag in tags(rels_xml, "Relationship") {
        if let (Some(id), Some(target)) = (attr(tag, "Id"), attr(tag, "Target")) {
            out.insert(id.to_string(), resolve(part, target));
        }
    }
    out
}

/// Every `<name ...>` / `<name .../>` tag in `xml` (any prefix: `name` is the local name).
fn tags<'a>(xml: &'a str, local: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find('<') {
        let tail = &rest[at..];
        let Some(end) = tail.find('>') else { break };
        let tag = &tail[..=end];
        let name = tag[1..].split([' ', '/', '>']).next().unwrap_or("");
        if name.rsplit(':').next() == Some(local) {
            out.push(tag);
        }
        rest = &tail[end + 1..];
    }
    out
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    for quote in ['"', '\''] {
        let pat = format!("{name}={quote}");
        // The attribute name must not be the tail of a longer name (`r:embed` vs `embed`):
        // callers pass the full written name, and a match is checked for a name boundary.
        let mut rest = tag;
        while let Some(at) = rest.find(&pat) {
            let before = rest[..at].chars().next_back();
            if before.is_some_and(|c| c.is_whitespace()) {
                let value = &rest[at + pat.len()..];
                return value.split(quote).next();
            }
            rest = &rest[at + pat.len()..];
        }
    }
    None
}

/// Story parts that can hold pictures.
fn is_story_part(name: &str) -> bool {
    name.starts_with("word/") && name.ends_with(".xml") && !name.contains("/_rels/")
}

/// Reading: point each blip that carries `asvg:svgBlip` at the SVG part.
pub fn prefer_svg(bytes: &[u8]) -> Vec<u8> {
    // The package is compressed, so look at its part names: no SVG part, nothing to do.
    let has_svg = craft_zip::Archive::open(bytes, craft_zip::Limits { max_entries: MAX_ENTRIES, max_total_bytes: MAX_TOTAL })
        .map(|z| z.names().any(|n| n.to_ascii_lowercase().ends_with(".svg")))
        .unwrap_or(false);
    if !has_svg {
        return bytes.to_vec();
    }
    let Some(mut entries) = unpack(bytes) else { return bytes.to_vec() };
    let parts: Vec<String> = entries.iter().map(|(n, _)| n.clone()).filter(|n| is_story_part(n)).collect();
    let mut changed = false;
    for part in parts {
        let Some(xml) = get(&entries, &part).and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string) else { continue };
        if !xml.contains("svgBlip") {
            continue;
        }
        // For each svgBlip embed id, the blip embed id it belongs to is the nearest
        // preceding blip tag's embed. Rewrite that one occurrence.
        let mut out = xml.clone();
        for tag in tags(&xml, "svgBlip") {
            let Some(svg_id) = attr(tag, "r:embed").or_else(|| attr(tag, "embed")) else { continue };
            let Some(tag_at) = out.find(tag) else { continue };
            let head = &out[..tag_at];
            let Some(blip_at) = head.rfind("<a:blip").or_else(|| head.rfind(":blip ")) else { continue };
            let blip_tag_end = out[blip_at..].find('>').map(|i| blip_at + i).unwrap_or(blip_at);
            let blip_tag = out[blip_at..=blip_tag_end].to_string();
            if let Some(old) = attr(&blip_tag, "r:embed").or_else(|| attr(&blip_tag, "embed"))
                && old != svg_id
            {
                let replaced = blip_tag.replacen(&format!("\"{old}\""), &format!("\"{svg_id}\""), 1);
                out.replace_range(blip_at..=blip_tag_end, &replaced);
                changed = true;
            }
        }
        if out != xml
            && let Some(slot) = get_mut(&mut entries, &part)
        {
            *slot = out.into_bytes();
        }
    }
    if changed { pack(&entries).unwrap_or_else(|| bytes.to_vec()) } else { bytes.to_vec() }
}

/// Writing: give every blip embedding an `.svg` part a PNG fallback and the asvg extension.
pub fn add_fallbacks(bytes: &[u8]) -> Vec<u8> {
    let Some(mut entries) = unpack(bytes) else { return bytes.to_vec() };
    if !entries.iter().any(|(n, _)| n.to_ascii_lowercase().ends_with(".svg")) {
        return bytes.to_vec();
    }
    let parts: Vec<String> = entries.iter().map(|(n, _)| n.clone()).filter(|n| is_story_part(n)).collect();
    let mut changed = false;
    let mut counter = 0usize;
    for part in parts {
        let rels = rels_name(&part);
        let Some(rels_xml) = get(&entries, &rels).and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string) else { continue };
        let targets = rel_targets(&part, &rels_xml);
        let svg_rels: Vec<(String, String)> =
            targets.into_iter().filter(|(_, t)| t.to_ascii_lowercase().ends_with(".svg") && get(&entries, t).is_some()).collect();
        if svg_rels.is_empty() {
            continue;
        }
        let Some(mut xml) = get(&entries, &part).and_then(|b| std::str::from_utf8(b).ok()).map(str::to_string) else { continue };
        let mut new_rels = String::new();
        for (svg_id, svg_part) in svg_rels {
            // Skip when unused here, or already carrying the extension for this id.
            if !xml.contains(&format!("r:embed=\"{svg_id}\"")) || tags(&xml, "svgBlip").iter().any(|t| attr(t, "r:embed") == Some(svg_id.as_str())) {
                continue;
            }
            let Some(svg_bytes) = get(&entries, &svg_part).map(<[u8]>::to_vec) else { continue };
            let Some(png) = rasterize_png(&svg_bytes) else {
                log::warn!("docx: no PNG fallback for {svg_part}; the SVG stays the blip embed");
                continue;
            };
            counter += 1;
            let stem = svg_part.rsplit('/').next().unwrap_or("image").trim_end_matches(".svg").trim_end_matches(".SVG");
            let dir = svg_part.rsplit_once('/').map(|(d, _)| d).unwrap_or("word/media");
            let mut fallback = format!("{dir}/{stem}-fallback.png");
            while get(&entries, &fallback).is_some() {
                counter += 1;
                fallback = format!("{dir}/{stem}-fallback{counter}.png");
            }
            let png_id = format!("rIdSvgFallback{counter}");
            if rels_xml.contains(&format!("Id=\"{png_id}\"")) {
                continue;
            }
            // Target relative to the story part's folder, like the SVG rel's own target.
            let rel_target =
                fallback.strip_prefix(&format!("{}/", part.rsplit_once('/').map(|(d, _)| d).unwrap_or(""))).unwrap_or(&fallback).to_string();
            new_rels.push_str(&format!("<Relationship Id=\"{png_id}\" Type=\"{IMAGE_REL}\" Target=\"{rel_target}\"/>"));
            entries.push((fallback, png));
            xml = rewrite_blip(&xml, &svg_id, &png_id);
            changed = true;
        }
        if changed {
            if let Some(slot) = get_mut(&mut entries, &part) {
                *slot = xml.into_bytes();
            }
            if !new_rels.is_empty()
                && let Some(slot) = get_mut(&mut entries, &rels)
            {
                let text = String::from_utf8_lossy(slot).into_owned();
                *slot = text.replace("</Relationships>", &format!("{new_rels}</Relationships>")).into_bytes();
            }
        }
    }
    if !changed {
        return bytes.to_vec();
    }
    // The fallback needs a png content type; the SVG one craft-docx already writes.
    if let Some(slot) = get_mut(&mut entries, "[Content_Types].xml") {
        let text = String::from_utf8_lossy(slot).into_owned();
        if !text.contains("Extension=\"png\"") {
            *slot = text.replace("</Types>", "<Default Extension=\"png\" ContentType=\"image/png\"/></Types>").into_bytes();
        }
    }
    pack(&entries).unwrap_or_else(|| bytes.to_vec())
}

/// Move `svg_id`'s blip embed to `png_id` and add the asvg extension naming `svg_id`.
fn rewrite_blip(xml: &str, svg_id: &str, png_id: &str) -> String {
    let ext = format!("<a:extLst><a:ext uri=\"{SVG_EXT_URI}\"><asvg:svgBlip xmlns:asvg=\"{SVG_NS}\" r:embed=\"{svg_id}\"/></a:ext></a:extLst>");
    let mut out = String::with_capacity(xml.len() + ext.len());
    let mut rest = xml;
    loop {
        let Some(at) = rest.find("<a:blip") else {
            out.push_str(rest);
            break;
        };
        let tail = &rest[at..];
        let Some(end) = tail.find('>') else {
            out.push_str(rest);
            break;
        };
        let tag = &tail[..=end];
        if attr(tag, "r:embed") != Some(svg_id) {
            out.push_str(&rest[..at + end + 1]);
            rest = &tail[end + 1..];
            continue;
        }
        let open = tag.trim_end_matches("/>").trim_end_matches('>').replace(&format!("r:embed=\"{svg_id}\""), &format!("r:embed=\"{png_id}\""));
        if tag.ends_with("/>") {
            out.push_str(&rest[..at]);
            out.push_str(&open);
            out.push('>');
            out.push_str(&ext);
            out.push_str("</a:blip>");
            rest = &tail[end + 1..];
        } else {
            // Effects may sit inside; the extension list goes last, before </a:blip>.
            let Some(close) = tail.find("</a:blip>") else {
                out.push_str(rest);
                break;
            };
            out.push_str(&rest[..at]);
            out.push_str(&open);
            out.push('>');
            out.push_str(&tail[end + 1..close]);
            out.push_str(&ext);
            out.push_str("</a:blip>");
            rest = &tail[close + "</a:blip>".len()..];
        }
    }
    out
}

/// The SVG rasterised as a PNG for readers without SVG, at its natural size (capped).
/// Text uses system fonts with the generic-family repair the renderer applies (#1910).
fn rasterize_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use craft_svg::tree::{draw, usvg};
    static FONTS: std::sync::OnceLock<std::sync::Arc<usvg::fontdb::Database>> = std::sync::OnceLock::new();
    let fonts = FONTS.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        let loaded: Vec<String> = db.faces().flat_map(|f| f.families.iter().map(|(name, _)| name.clone())).collect();
        let pick = |candidates: &[&str]| {
            candidates
                .iter()
                .find(|c| loaded.iter().any(|name| name.eq_ignore_ascii_case(c)))
                .map(|c| c.to_string())
                .or_else(|| loaded.first().cloned())
        };
        for (generic, candidates) in [
            (usvg::fontdb::Family::SansSerif, &["DejaVu Sans", "Liberation Sans", "Noto Sans", "Arial", "Helvetica"][..]),
            (usvg::fontdb::Family::Serif, &["DejaVu Serif", "Liberation Serif", "Noto Serif", "Times New Roman", "Times"][..]),
            (usvg::fontdb::Family::Monospace, &["DejaVu Sans Mono", "Liberation Mono", "Noto Sans Mono", "Courier New", "Courier"][..]),
        ] {
            if !loaded.iter().any(|name| name.eq_ignore_ascii_case(db.family_name(&generic)))
                && let Some(name) = pick(candidates)
            {
                match generic {
                    usvg::fontdb::Family::SansSerif => db.set_sans_serif_family(name),
                    usvg::fontdb::Family::Serif => db.set_serif_family(name),
                    _ => db.set_monospace_family(name),
                }
            }
        }
        std::sync::Arc::new(db)
    });
    let options = usvg::Options { fontdb: std::sync::Arc::clone(fonts), font_family: "sans-serif".into(), ..Default::default() };
    let tree = craft_svg::tree::parse(bytes, &craft_svg::tree::Limits::default(), &options).ok()?;
    let size = tree.size();
    let (nw, nh) = (size.width(), size.height());
    if !(nw.is_finite() && nh.is_finite() && nw > 0.0 && nh > 0.0) {
        return None;
    }
    let scale = (1024.0 / nw.max(nh)).min(2.0);
    let w = ((nw * scale).ceil() as u32).clamp(1, 1024);
    let h = ((nh * scale).ceil() as u32).clamp(1, 1024);
    let ts = usvg::Transform::from_scale(w as f32 / nw, h as f32 / nh);
    let pm = draw::render(&tree, ts, w, h, 0, 64 << 20).ok()?;
    // tiny-skia is premultiplied; un-premultiply for the PNG.
    let mut rgba = pm.data().to_vec();
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = u32::from(px[3]);
        if a > 0 && a < 255 {
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let img = image::RgbaImage::from_raw(w, h, rgba)?;
    wordcraft_geom::picture::encode_png(&image::DynamicImage::ImageRgba8(img)).ok()
}
