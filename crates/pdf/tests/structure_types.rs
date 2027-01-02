//! Application-defined structure types and their role-map entries.
#![cfg(feature = "write")]
#![allow(clippy::unwrap_used, clippy::panic)]

use backend::configure::PdfVersion;
use backend::page::PageSettings;
use backend::tagging::{ContentTag, SpanTag, TagGroup, TagKind, TagTree};
use craft_pdf::write::{Metadata, Writer, backend};

/// One tagged paragraph whose element is the custom type `Story` standing for `Sect`.
fn tagged_document(version: Option<PdfVersion>) -> String {
    let configuration = version.map(|v| craft_pdf::write::configuration(v, None).unwrap());
    let mut settings = backend::SerializeSettings { compress_content_streams: false, enable_tagging: true, ..Default::default() };
    if let Some(configuration) = configuration {
        settings.configuration = configuration;
    }
    let mut writer = Writer::new(settings, Metadata::default());
    let mut page = writer.document_mut().start_page_with(PageSettings::from_wh(100.0, 100.0).unwrap());
    let mut surface = page.surface();
    let id = surface.start_tagged(ContentTag::Span(SpanTag::empty()));
    surface.end_tagged();
    surface.finish();
    page.finish();
    let story = TagKind::custom("Story", TagKind::Section(backend::tagging::Tag::Section)).unwrap();
    let mut tree = TagTree::new();
    tree.push(TagGroup::with_children(story, vec![id.into()]));
    writer.document_mut().set_tag_tree(tree);
    String::from_utf8_lossy(&writer.finish().unwrap()).into_owned()
}

#[test]
fn a_custom_type_is_written_with_a_role_map_entry_to_its_standard_type() {
    let pdf = tagged_document(None);
    assert!(pdf.contains("/S/Story"), "the element carries the custom type");
    assert!(pdf.contains("/RoleMap"), "{pdf}");
    let map = &pdf[pdf.find("/RoleMap").unwrap()..];
    assert!(map[..map.find(">>").unwrap()].contains("/Story/Sect"), "Story maps to Sect");
}

#[test]
fn pdf_2_0_maps_a_custom_type_in_the_krilla_namespace() {
    let pdf = tagged_document(Some(PdfVersion::Pdf20));
    assert!(pdf.contains("/S/Story"));
    let map = &pdf[pdf.find("/RoleMapNS").unwrap()..];
    assert!(map[..map.find(">>").unwrap()].contains("/Story[/Sect "), "Story maps to Sect in the namespace role map");
    assert!(pdf.contains("/S/Story/NS "), "the element names its namespace");
}

#[test]
fn a_custom_type_cannot_take_over_a_standard_name_or_an_unmappable_role() {
    use backend::tagging::CustomTagError;
    let section = || TagKind::Section(backend::tagging::Tag::Section);
    assert_eq!(TagKind::custom("P", section()), Err(CustomTagError::ReservedName));
    assert_eq!(TagKind::custom("H3", section()), Err(CustomTagError::ReservedName));
    assert_eq!(TagKind::custom("", section()), Err(CustomTagError::InvalidName));
    let article = TagKind::Article(backend::tagging::Tag::Article);
    assert_eq!(TagKind::custom("Body", article), Err(CustomTagError::UnsupportedRole));
    let story = TagKind::custom("Story", section()).unwrap();
    assert_eq!(TagKind::custom("Again", story), Err(CustomTagError::UnsupportedRole));
}

/// One tagged span whose element is `kind`, written with `configuration`.
fn write_with(kind: TagKind, configuration: Option<backend::configure::Configuration>) -> Result<String, craft_pdf::write::WriteError> {
    write_all_with(vec![kind], configuration)
}

/// One tagged span for each of `kinds`, its element, side by side in that order, written with `configuration`. The
/// document has the title and the outline that PDF/UA asks for.
fn write_all_with(kinds: Vec<TagKind>, configuration: Option<backend::configure::Configuration>) -> Result<String, craft_pdf::write::WriteError> {
    let mut settings = backend::SerializeSettings { compress_content_streams: false, enable_tagging: true, ..Default::default() };
    if let Some(configuration) = configuration {
        settings.configuration = configuration;
    }
    let mut writer = Writer::new(settings, Metadata { title: Some("Structure types".to_owned()), ..Metadata::default() });
    writer.document_mut().set_outline(backend::outline::Outline::new());
    let mut page = writer.document_mut().start_page_with(PageSettings::from_wh(100.0, 100.0).unwrap());
    let mut surface = page.surface();
    let mut tree = TagTree::new();
    for kind in kinds {
        let id = surface.start_tagged(ContentTag::Span(SpanTag::empty()));
        surface.end_tagged();
        tree.push(TagGroup::with_children(kind, vec![id.into()]));
    }
    surface.finish();
    page.finish();
    writer.document_mut().set_tag_tree(tree);
    writer.finish().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[test]
fn a_custom_type_keeps_the_attributes_of_its_role() {
    let figure = || backend::tagging::Tag::Figure(Some("A red square".to_string()));
    let pdf = write_with(TagKind::custom("Picture", figure().into()).unwrap(), None).unwrap();
    assert!(pdf.contains("/S/Picture") && pdf.contains("/Alt"), "the custom element carries its role's alt text: {pdf}");
    assert!(pdf.contains("A red square"));

    // The alt-text check of PDF/UA applies to a custom type standing for a Figure.
    let ua = backend::configure::ConfigurationBuilder::new().with_accessibility_validator(backend::configure::Accessibility::UA1).finish().unwrap();
    let without_alt = TagKind::custom("Picture", backend::tagging::Tag::Figure(None).into()).unwrap();
    let error = write_with(without_alt, Some(ua)).unwrap_err();
    assert!(format!("{error:?}").contains("MissingAltText"), "{error:?}");
}

#[test]
fn a_custom_title_is_mapped_to_title_in_pdf_2_0_and_to_a_paragraph_before() {
    let write = |configuration| write_with(TagKind::custom("CoverTitle", backend::tagging::Tag::Title.into()).unwrap(), configuration).unwrap();
    let map_of = |pdf: &str, key: &str| {
        let map = &pdf[pdf.find(key).unwrap()..];
        map[..map.find(">>").unwrap()].to_owned()
    };
    let pdf = write(Some(craft_pdf::write::configuration(PdfVersion::Pdf20, None).unwrap()));
    let map = map_of(&pdf, "/RoleMapNS");
    assert!(map.contains("/CoverTitle[/Title "), "{map}");
    let map = map_of(&write(None), "/RoleMap");
    assert!(map.contains("/CoverTitle/P"), "{map}");
}

/// The role map gives a name one role, so PDF/UA's checks of every element with that name follow the role that was
/// registered first.
#[test]
fn custom_types_that_share_a_name_are_checked_as_the_role_registered_first() {
    use backend::tagging::Tag;
    let figure = |alt: Option<&str>| TagKind::from(Tag::Figure(alt.map(str::to_owned)));
    let formula = |alt: Option<&str>| TagKind::from(Tag::Formula(alt.map(str::to_owned)));
    let heading = |title: Option<&str>| TagKind::from(Tag::Hn(std::num::NonZeroU16::MIN, title.map(str::to_owned)));
    let section = || TagKind::Section(Tag::Section);
    let cases = [
        ("figure, section", figure(Some("A box")), section(), Some("MissingAltText")),
        ("formula, section", formula(Some("A sum")), section(), Some("MissingAltText")),
        ("heading, section", heading(Some("A title")), section(), Some("MissingHeadingTitle")),
        ("figure, figure", figure(Some("A box")), figure(Some("Another box")), None),
        ("section, figure", section(), figure(None), None),
        ("section, heading", section(), heading(None), None),
    ];
    for (name, first, second, missing) in cases {
        let ua =
            backend::configure::ConfigurationBuilder::new().with_accessibility_validator(backend::configure::Accessibility::UA1).finish().unwrap();
        let kinds = [first, second].map(|role| TagKind::custom("Box", role).unwrap());
        let result = write_all_with(kinds.into(), Some(ua)).map(|_| ()).map_err(|error| format!("{error:?}"));
        let error = result.err().unwrap_or_default();
        assert_eq!(error.is_empty(), missing.is_none(), "{name}: {error}");
        for fault in ["MissingAltText", "MissingHeadingTitle"] {
            assert_eq!(error.contains(fault), missing == Some(fault), "{name}: {error}");
        }
    }
}
