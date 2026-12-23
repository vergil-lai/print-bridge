use print_bridge_cli::client::{read_frame, write_frame};
use std::{fs, io::Write, path::Path, process::Stdio, time::Duration};
use tokio::process::{Child, Command};
use zip::{write::SimpleFileOptions, ZipWriter};

fn chinese_docx(path: &Path) {
    let mut zip = ZipWriter::new(fs::File::create(path).unwrap());
    for (name, xml) in [
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        ),
        (
            "word/document.xml",
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:rPr><w:rFonts w:ascii="Noto Sans SC" w:eastAsia="Noto Sans SC"/></w:rPr><w:t>中文送货单</w:t></w:r></w:p></w:body></w:document>"#,
        ),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

async fn convert(child: &mut Child, path: &Path) -> serde_json::Value {
    write_frame(
        child.stdin.as_mut().unwrap(),
        &serde_json::to_vec(path).unwrap(),
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(60),
        read_frame(child.stdout.as_mut().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::from_slice(&reply).unwrap()
}

#[tokio::test]
async fn same_worker_rejects_missing_formula_and_converts_two_chinese_documents() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_print-bridge"))
        .arg("--office-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let invalid = dir.path().join("no-cache.xlsx");
    let mut zip = ZipWriter::new(fs::File::create(&invalid).unwrap());
    zip.start_file("xl/worksheets/sheet2.xml", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(
        b"<worksheet><sheetData><row><c><f>A1*2</f><v/></c></row></sheetData></worksheet>",
    )
    .unwrap();
    zip.finish().unwrap();
    assert_eq!(convert(&mut child, &invalid).await["Err"], "MissingFormula");
    assert!(!invalid.with_extension("pdf").exists());

    for name in ["中文送货单.docx", "second.docx"] {
        let path = dir.path().join(name);
        chinese_docx(&path);
        let reply = convert(&mut child, &path).await;
        assert!(reply["Ok"].is_number(), "{reply}");
        assert!(fs::read(path.with_extension("pdf"))
            .unwrap()
            .starts_with(b"%PDF-"));
    }
    drop(child.stdin.take());
    assert!(tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
