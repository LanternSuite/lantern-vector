// Modified from upstream by Bluetwinklez (renamed for Lantern); see NOTICE.
//! Reads the document portion of a native envelope. The pinned shared codec supplies
//! attachment handling but its envelope validator predates the Lantern format ID.

use std::{collections::BTreeMap, fmt};

use lantern_lantern_vector_format::{Error, Image, ReadError};
use lantern_vector_doc::Document;
use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor, value::SeqAccessDeserializer};
use serde::{Deserialize, Deserializer};

use crate::{DOCUMENT_EXTENSIONS, VERSION};

const MEMBERS: &[&str] = &["format", "version", "document", "images", "profiles"];

#[derive(Deserialize)]
#[serde(rename = "File")]
pub(crate) struct Contents {
    pub format: String,
    pub version: u32,
    pub document: Document,
    #[serde(default)]
    pub images: BTreeMap<String, Image>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Image>,
}

impl Contents {
    pub(crate) fn read(json: &[u8], read_pdf: bool) -> Result<(Self, bool), ReadError> {
        let mut de = serde_json::Deserializer::from_slice(json);
        let (file, pdf) = de.deserialize_struct("File", MEMBERS, Members { read_pdf })?;
        de.end()?;
        if !DOCUMENT_EXTENSIONS.contains(&file.format.as_str()) {
            return Err(ReadError::Envelope(Error::Format(file.format)));
        }
        if file.version > VERSION {
            return Err(ReadError::Envelope(Error::TooNew(file.version)));
        }
        Ok((file, pdf))
    }
}

struct Members {
    read_pdf: bool,
}

impl<'de> Visitor<'de> for Members {
    type Value = (Contents, bool);

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("struct File")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Contents::deserialize(SeqAccessDeserializer::new(seq)).map(|file| (file, false))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let (mut format, mut version, mut document, mut images, mut profiles) = (None, None, None, None, None);
        let mut pdf_compatible = None;
        let mut pdf_present = false;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "format" => once(&mut map, &mut format, "format")?,
                "version" => once(&mut map, &mut version, "version")?,
                "document" => once(&mut map, &mut document, "document")?,
                "images" => once(&mut map, &mut images, "images")?,
                "profiles" => once(&mut map, &mut profiles, "profiles")?,
                "pdfCompatible" if self.read_pdf => pdf_compatible = map.next_value::<Option<bool>>()?,
                "pdf" if self.read_pdf => pdf_present = map.next_value::<Option<IgnoredAny>>()?.is_some(),
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        let file = Contents {
            format: format.ok_or_else(|| de::Error::missing_field("format"))?,
            version: version.ok_or_else(|| de::Error::missing_field("version"))?,
            document: document.ok_or_else(|| de::Error::missing_field("document"))?,
            images: images.unwrap_or_default(),
            profiles: profiles.unwrap_or_default(),
        };
        Ok((file, pdf_compatible.unwrap_or(pdf_present)))
    }
}

fn once<'de, A: MapAccess<'de>, T: Deserialize<'de>>(map: &mut A, slot: &mut Option<T>, name: &'static str) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}
