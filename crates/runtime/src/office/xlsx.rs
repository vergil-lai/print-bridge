//! 流式检查工作表中的公式缓存，不在 Agent 中计算公式。
use quick_xml::{events::Event, Reader};
use std::io::{BufRead, BufReader, Cursor};
use zip::ZipArchive;

use super::native::NativeError;

/// 检查所有工作表，避免将缺少计算结果的单元格打印为空白。
pub(super) fn check_formula_cache(data: &[u8]) -> Result<(), NativeError> {
    let mut archive = ZipArchive::new(Cursor::new(data)).map_err(|_| NativeError::Conversion)?;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| NativeError::Conversion)?;
        let name = entry.name().map_err(|_| NativeError::Conversion)?;
        if name.starts_with("xl/worksheets/")
            && name.ends_with(".xml")
            && missing_cache(BufReader::new(entry)).map_err(|_| NativeError::Conversion)?
        {
            return Err(NativeError::MissingFormula);
        }
    }
    Ok(())
}

/// 只有字符串公式允许显式的空结果，数值公式需要非空的 v 元素。
fn missing_cache(source: impl BufRead) -> Result<bool, quick_xml::Error> {
    let mut reader = Reader::from_reader(source);
    reader.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    let (mut formula, mut cached, mut string, mut in_value) = (false, false, false, false);
    loop {
        match reader.read_event_into(&mut buf)? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                "c" => {
                    formula = false;
                    cached = false;
                    string = tag
                        .try_get_attribute("t")?
                        .is_some_and(|a| a.value.as_ref() == "str");
                }
                "f" => formula = true,
                "v" => {
                    in_value = true;
                    cached = string;
                }
                _ => {}
            },
            Event::Text(text) if in_value => cached |= !text.trim_ascii().is_empty(),
            Event::CData(text) if in_value => cached |= !text.trim_ascii().is_empty(),
            Event::End(tag) => match tag.local_name().as_ref() {
                "v" => in_value = false,
                "c" if formula && !cached => return Ok(true),
                _ => {}
            },
            Event::Eof => return Ok(false),
            _ => {}
        }
        buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_missing_values_from_zero_and_empty_strings() {
        for (xml, missing) in [
            ("<c><f>A1*2</f></c>", true),
            ("<c><f>A1*2</f><v></v></c>", true),
            ("<c><f>A1*2</f><v> </v></c>", true),
            (r#"<x:c><x:f t="shared"/><x:v/></x:c>"#, true),
            ("<c><f>A1*2</f><v>0</v></c>", false),
            (r#"<c t="str"><f>IF(A1=0,"",A1)</f><v/></c>"#, false),
            (r#"<c t="str"><f>A1</f></c>"#, true),
            ("<c/><c><v>1</v></c><c><f>A1</f></c>", true),
            ("<c><f>A1</f><v>42</v></c><c/>", false),
        ] {
            assert_eq!(missing_cache(xml.as_bytes()).unwrap(), missing, "{xml}");
        }
    }
}
