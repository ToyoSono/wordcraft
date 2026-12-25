//! SVG pictures (#1910): written with a PNG fallback and the `asvg:svgBlip` extension
//! Word uses, and read back as vector data, including from a Word-shaped package.

use wordcraft_doc::props::CharProps;
use wordcraft_doc::{Document, InlineObject, Paragraph, para_block};

const SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/><text x="4" y="15" font-size="12">OH</text></svg>"#;

fn doc_with_svg() -> Document {
    let mut d = Document::new();
    let key = d.add_media(SVG.to_vec(), "svg");
    let mut p = Paragraph::default();
    p.insert_object(
        0,
        InlineObject::Image {
            media: key,
            w: 30.0,
            h: 15.0,
            alt: String::new(),
            float: Default::default(),
            crop: [0.0; 4],
            fx: Default::default(),
            ole: None,
        },
        &CharProps::default(),
    )
    .unwrap();
    d.body = vec![para_block(p)];
    d
}

fn parts(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut z = craft_zip::Archive::open(bytes, craft_zip::Limits { max_entries: 10_000, max_total_bytes: 64 << 20 }).unwrap();
    let names: Vec<String> = z.names().map(|n| n.into_owned()).collect();
    names.into_iter().map(|n| (n.clone(), z.read(&n, 16 << 20).unwrap().unwrap_or_default())).collect()
}

#[test]
fn svg_picture_writes_fallback_and_svg_blip_and_reads_back_as_vector() {
    let bytes = wordcraft_docx::write(&doc_with_svg()).unwrap();
    let parts = parts(&bytes);
    let names: Vec<&str> = parts.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.iter().any(|n| n.ends_with(".svg")), "the SVG part is kept: {names:?}");
    assert!(names.iter().any(|n| n.ends_with("-fallback.png")), "a PNG fallback is written: {names:?}");
    let document = parts.iter().find(|(n, _)| n == "word/document.xml").map(|(_, b)| String::from_utf8_lossy(b).into_owned()).unwrap();
    assert!(document.contains("asvg:svgBlip"), "the asvg extension is written: {document}");
    assert!(document.contains("{96DAC541-7B7A-43D3-8B79-37D633B846F1}"), "with Word's extension URI");
    let types = parts.iter().find(|(n, _)| n == "[Content_Types].xml").map(|(_, b)| String::from_utf8_lossy(b).into_owned()).unwrap();
    assert!(types.contains("image/svg+xml") && types.contains("image/png"), "both content types: {types}");

    let back = wordcraft_docx::read(&bytes).unwrap();
    assert!(
        back.media.iter().any(|(k, v)| k.ends_with(".svg") && v.as_slice() == SVG),
        "the vector data reads back, not the fallback: {:?}",
        back.media.keys().collect::<Vec<_>>()
    );
}

/// A package in the shape Word writes (PNG embed, SVG in the extension) reads as SVG.
#[test]
fn word_svg_blip_package_reads_as_vector() {
    let written = wordcraft_docx::write(&doc_with_svg()).unwrap();
    // The written package already has Word's shape; reading it is the assertion above.
    // Here the fallback is replaced by unrelated bytes to prove it is not what loads.
    let mut entries = parts(&written);
    for (name, bytes) in &mut entries {
        if name.ends_with("-fallback.png") {
            *bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        }
    }
    let mut zw = craft_zip::Writer::new();
    for (name, bytes) in &entries {
        zw.add(name, bytes, craft_zip::Compression::Deflated).unwrap();
    }
    let back = wordcraft_docx::read(&zw.finish().unwrap()).unwrap();
    assert!(back.media.values().any(|v| v.as_slice() == SVG), "SVG loads, not the fallback");
}
