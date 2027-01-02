use crate::protocol::EffectivePaper;
use image::{DynamicImage, GenericImageView, ImageBuffer, ImageFormat, ImageReader, Rgb};
use printpdf::{
    ops::PdfFontHandle, BuiltinFont, Color, Line, LinePoint, Mm, Op, PdfDocument, PdfPage,
    PdfSaveOptions, Point, Pt, RawImage, RawImageData, RawImageFormat, Rgb as PdfRgb, TextItem,
    XObjectTransform,
};
use std::{fs, io::Read, path::Path};
use thiserror::Error;

const HEADER_SIZE: usize = 8;
const DEFAULT_DPI: f32 = 203.0;

/// Agent 在打印前可以校验或规范化的文档格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    Pdf,
    Png,
    Jpeg,
}

/// 用于把图片放入目标纸张尺寸内的矩形区域。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FitRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// 检测或规范化可打印文档时返回的错误。
#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("unsupported document format")]
    UnsupportedFormat,
    #[error("invalid image dimensions")]
    InvalidImageDimensions,
    #[error("cannot load test page font")]
    TestPageFont,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Image(#[from] image::ImageError),
}

/// 文档检测和 PDF 生成的统一返回结果。
pub type DocumentResult<T> = Result<T, DocumentError>;

/// 根据文件开头字节检测文档格式。
pub fn detect_format_from_bytes(bytes: &[u8]) -> Option<DocumentFormat> {
    if bytes.starts_with(b"%PDF-") {
        Some(DocumentFormat::Pdf)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(DocumentFormat::Png)
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some(DocumentFormat::Jpeg)
    } else {
        None
    }
}

/// 只读取文件签名头来检测文件格式。
pub fn detect_format(path: &Path) -> DocumentResult<Option<DocumentFormat>> {
    let mut header = [0_u8; HEADER_SIZE];
    let bytes_read = fs::File::open(path)?.read(&mut header)?;

    Ok(detect_format_from_bytes(&header[..bytes_read]))
}

/// 计算图片在页面中居中且完整包含的排版矩形。
pub fn fit_contain(
    image_width: f64,
    image_height: f64,
    page_width: f64,
    page_height: f64,
) -> DocumentResult<FitRect> {
    if !is_positive_finite(image_width)
        || !is_positive_finite(image_height)
        || !is_positive_finite(page_width)
        || !is_positive_finite(page_height)
    {
        return Err(DocumentError::InvalidImageDimensions);
    }

    let scale = (page_width / image_width).min(page_height / image_height);
    let width = image_width * scale;
    let height = image_height * scale;

    Ok(FitRect {
        x: (page_width - width) / 2.0,
        y: (page_height - height) / 2.0,
        width,
        height,
    })
}

/// 把 PNG 或 JPEG 转成匹配目标纸张的一页 PDF。
pub fn image_to_pdf(
    image_path: &Path,
    paper: &EffectivePaper,
    output_path: &Path,
) -> DocumentResult<()> {
    scaled_image_to_pdf(image_path, paper, output_path, Default::default(), false)
}

/// 按标签 DPI 确定原始物理尺寸，仅缩小时限制最大比例。
pub(crate) fn scaled_image_to_pdf(
    image_path: &Path,
    paper: &EffectivePaper,
    output_path: &Path,
    scale: print_bridge_core::profiles::Scale,
    auto: bool,
) -> DocumentResult<()> {
    use print_bridge_core::profiles::Scale;
    let image_format = match detect_format(image_path)? {
        Some(DocumentFormat::Png) => ImageFormat::Png,
        Some(DocumentFormat::Jpeg) => ImageFormat::Jpeg,
        _ => return Err(DocumentError::UnsupportedFormat),
    };

    paper
        .validate()
        .map_err(|_| DocumentError::InvalidImageDimensions)?;

    let mut image_reader = ImageReader::open(image_path)?;
    image_reader.set_format(image_format);
    let image = image_reader.decode()?;
    let (image_width, image_height) = image.dimensions();
    if image_width == 0 || image_height == 0 {
        return Err(DocumentError::InvalidImageDimensions);
    }

    let natural_width_mm = image_width as f64 * 25.4 / f64::from(DEFAULT_DPI);
    let natural_height_mm = image_height as f64 * 25.4 / f64::from(DEFAULT_DPI);
    let mut paper = paper.clone();
    if scale == Scale::Shrink {
        // 让驱动按可打印区域仅缩小一次，避免纸张白边带着小图一起缩小。
        paper.width_mm = natural_width_mm;
        paper.height_mm = natural_height_mm;
    } else if auto
        && image_width != image_height
        && (image_width > image_height) != (paper.width_mm > paper.height_mm)
    {
        std::mem::swap(&mut paper.width_mm, &mut paper.height_mm);
    }
    let raw_image = raw_image_from_dynamic_image(image);

    // PDF 打印坐标使用物理单位，所以先把图片像素映射到稳定的
    // 标签打印机 DPI，再缩放进计算好的排版矩形。
    let mut doc = PdfDocument::new("print-bridge-document");
    let image_id = doc.add_image(&raw_image);
    let fit = if scale != Scale::Fit {
        FitRect {
            x: (paper.width_mm - natural_width_mm) / 2.,
            y: (paper.height_mm - natural_height_mm) / 2.,
            width: natural_width_mm,
            height: natural_height_mm,
        }
    } else {
        fit_contain(
            image_width as f64,
            image_height as f64,
            paper.width_mm,
            paper.height_mm,
        )?
    };
    let page = PdfPage::new(
        Mm(paper.width_mm as f32),
        Mm(paper.height_mm as f32),
        vec![Op::UseXobject {
            id: image_id,
            transform: XObjectTransform {
                translate_x: Some(mm_to_pt(fit.x)),
                translate_y: Some(mm_to_pt(fit.y)),
                rotate: None,
                scale_x: Some((fit.width / natural_width_mm) as f32),
                scale_y: Some((fit.height / natural_height_mm) as f32),
                dpi: Some(DEFAULT_DPI),
                no_auto_scale: false,
            },
        }],
    );

    let bytes = doc
        .with_pages(vec![page])
        .save(&PdfSaveOptions::default(), &mut Vec::new());
    fs::write(output_path, bytes)?;

    Ok(())
}

/// 按实际纸张尺寸生成一张标准测试页或同一文档中的三张定位页。
pub fn test_pages_to_pdf(
    paper: &EffectivePaper,
    printer: &str,
    continuous: bool,
    output_path: &Path,
) -> DocumentResult<()> {
    calibration_pdf(paper, printer, continuous, false, output_path)
}

/// 双面校准增加有方向标识的背页，方便对照翻转边。
pub(crate) fn calibration_pdf(
    paper: &EffectivePaper,
    printer: &str,
    continuous: bool,
    duplex: bool,
    output_path: &Path,
) -> DocumentResult<()> {
    let (w, h) = (paper.width_mm, paper.height_mm);
    if !is_positive_finite(w) || !is_positive_finite(h) {
        return Err(DocumentError::InvalidImageDimensions);
    }

    let mut doc = PdfDocument::new("PrintBridge Test");
    let page = |ops| PdfPage::new(Mm(w as f32), Mm(h as f32), ops);
    let dimensions = format!("{} x {} mm", format_mm_label(w), format_mm_label(h));
    let pages = if continuous {
        (1..=3)
            .map(|n| page(alignment_ops(w, h, &dimensions, n)))
            .collect()
    } else {
        let font = printpdf::ParsedFont::from_bytes(crate::fonts::SANS, 0, &mut Vec::new())
            .ok_or(DocumentError::TestPageFont)?;
        let sans = PdfFontHandle::External(doc.add_font(&font));
        let mut pages = vec![page(standard_ops(w, h, &dimensions, printer, sans.clone()))];
        if duplex {
            pages.push(page(standard_ops(w, h, "BACK / TOP", printer, sans)))
        }
        pages
    };
    let bytes = doc
        .with_pages(pages)
        .save(&PdfSaveOptions::default(), &mut Vec::new());
    fs::write(output_path, bytes)?;
    Ok(())
}

/// 独立文字段使用绝对毫米坐标，避免 PDF 的相对移位累积。
fn text_at(ops: &mut Vec<Op>, x: f64, y: f64, size: f64, font: PdfFontHandle, text: &str) {
    ops.extend([
        Op::StartTextSection,
        Op::SetFont {
            font,
            size: mm_to_pt(size),
        },
        Op::SetTextCursor {
            pos: point_mm(x, y),
        },
        Op::ShowText {
            items: vec![TextItem::Text(text.to_owned())],
        },
        Op::EndTextSection,
    ]);
}

/// 输出设备信息、文字样张、灰阶、彩色块和不同粗细的线条。
fn standard_ops(w: f64, h: f64, dimensions: &str, printer: &str, sans: PdfFontHandle) -> Vec<Op> {
    let left = w * 0.09;
    let width = w - 2.0 * left;
    let size = (width / 19.0).min(h / 13.0).min(6.0);
    let regular = PdfFontHandle::Builtin(BuiltinFont::Helvetica);
    let bold = PdfFontHandle::Builtin(BuiltinFont::HelveticaBold);
    let mut ops = Vec::new();
    text_at(
        &mut ops,
        left,
        h * 0.84,
        size * 1.65,
        bold,
        "PrintBridge Test Page",
    );
    ops.push(Op::SetOutlineThickness { pt: Pt(0.7) });
    ops.push(Op::DrawLine {
        line: open_line(&[(left, h * 0.79), (w - left, h * 0.79)]),
    });
    let name = format!("Printer: {printer}");
    let name_size = size.min(width / name.chars().count() as f64);
    text_at(&mut ops, left, h * 0.71, name_size, sans.clone(), &name);
    text_at(
        &mut ops,
        left,
        h * 0.62,
        size,
        regular.clone(),
        &format!("Paper: {dimensions}"),
    );
    let system = format!(
        "{}  /  PrintBridge {}",
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION")
    );
    text_at(
        &mut ops,
        left,
        h * 0.53,
        size * 0.8,
        regular.clone(),
        &system,
    );
    text_at(
        &mut ops,
        left,
        h * 0.40,
        size,
        sans,
        "打印测试   Aa Bb Cc   0123456789",
    );
    if h >= 120.0 && width >= 80.0 {
        text_at(
            &mut ops,
            left,
            h * 0.355,
            8.0 * 25.4 / 72.0,
            regular,
            "8 pt   ABCDEFGHIJKLMNOPQRSTUVWXYZ   0123456789",
        );
    }

    let colors = [
        (0., 1., 1.),
        (1., 0., 1.),
        (1., 1., 0.),
        (1., 0., 0.),
        (0., 1., 0.),
        (0., 0., 1.),
        (0., 0., 0.),
    ];
    let step = width / colors.len() as f64;
    ops.push(Op::SetOutlineThickness {
        pt: mm_to_pt((h * 0.055).min(8.0)),
    });
    for (i, (r, g, b)) in colors.into_iter().enumerate() {
        let x = left + i as f64 * step;
        let color = Color::Rgb(PdfRgb {
            r,
            g,
            b,
            icc_profile: None,
        });
        for (y, col) in [(0.30, grayscale(i as f32 * 0.15)), (0.22, color)] {
            ops.push(Op::SetOutlineColor { col });
            ops.push(Op::DrawLine {
                line: open_line(&[(x, h * y), (x + step * 0.94, h * y)]),
            });
        }
    }
    ops.push(Op::SetOutlineColor {
        col: grayscale(0.0),
    });
    for (i, thickness) in [0.25, 0.5, 1.0, 2.0].into_iter().enumerate() {
        let x = left + i as f64 * width / 4.0;
        ops.push(Op::SetOutlineThickness { pt: Pt(thickness) });
        ops.push(Op::DrawLine {
            line: open_line(&[(x, h * 0.12), (x + width * 0.235, h * 0.12)]),
        });
    }
    ops
}

/// 三页共用定位角、十字线和中心毫米刻度，仅页码不同。
fn alignment_ops(w: f64, h: f64, dimensions: &str, number: u8) -> Vec<Op> {
    let side = w.min(h);
    let margin = (side * 0.08).min(10.0);
    let arm = (side * 0.16).min(18.0);
    let (cx, cy) = (w / 2.0, h / 2.0);
    let mut ops = vec![Op::SetOutlineThickness { pt: Pt(1.2) }];
    for (x, dx) in [(margin, arm), (w - margin, -arm)] {
        for (y, dy) in [(margin, arm), (h - margin, -arm)] {
            ops.push(Op::DrawLine {
                line: open_line(&[(x + dx, y), (x, y), (x, y + dy)]),
            });
        }
    }
    ops.push(Op::SetOutlineThickness { pt: Pt(0.5) });
    ops.push(Op::DrawLine {
        line: open_line(&[(margin, cy), (w - margin, cy)]),
    });
    ops.push(Op::DrawLine {
        line: open_line(&[(cx, margin), (cx, h - margin)]),
    });
    for i in -5..=5 {
        let d = f64::from(i);
        if i == 0 || d.abs() > side * 0.2 {
            continue;
        }
        let tick = if i % 5 == 0 { 2.0 } else { 1.0 };
        ops.push(Op::DrawLine {
            line: open_line(&[(cx + d, cy - tick), (cx + d, cy + tick)]),
        });
        ops.push(Op::DrawLine {
            line: open_line(&[(cx - tick, cy + d), (cx + tick, cy + d)]),
        });
    }

    let size = (side * 0.06).min(6.0);
    text_at(
        &mut ops,
        w * 0.11,
        h * 0.73,
        size,
        PdfFontHandle::Builtin(BuiltinFont::HelveticaBold),
        &format!("{number} / 3"),
    );
    text_at(
        &mut ops,
        w * 0.11,
        h * 0.22,
        size.min(w * 0.35 / dimensions.len() as f64 * 1.6),
        PdfFontHandle::Builtin(BuiltinFont::Helvetica),
        dimensions,
    );
    ops
}

fn open_line(points: &[(f64, f64)]) -> Line {
    Line {
        points: points.iter().map(|(x, y)| line_point(*x, *y)).collect(),
        is_closed: false,
    }
}

fn line_point(x: f64, y: f64) -> LinePoint {
    LinePoint {
        p: point_mm(x, y),
        bezier: false,
    }
}

fn point_mm(x: f64, y: f64) -> Point {
    Point {
        x: mm_to_pt(x),
        y: mm_to_pt(y),
    }
}

fn grayscale(value: f32) -> Color {
    Color::Rgb(PdfRgb {
        r: value,
        g: value,
        b: value,
        icc_profile: None,
    })
}

fn format_mm_label(value: f64) -> String {
    if value.fract().abs() < f64::EPSILON {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

/// 把毫米转换为 printpdf 变换所需的 PDF 点。
fn mm_to_pt(value: f64) -> Pt {
    Mm(value as f32).into()
}

/// 把图片转换为 printpdf 需要的 RGB 原始图片格式。
fn raw_image_from_dynamic_image(image: DynamicImage) -> RawImage {
    let (width, height, pixels) = flatten_to_white(image);

    RawImage {
        pixels: RawImageData::U8(pixels),
        width: width as usize,
        height: height as usize,
        data_format: RawImageFormat::RGB8,
        tag: Vec::new(),
    }
}

/// 把透明度合成到白底上，保证透明标签打印结果可预期。
fn flatten_to_white(image: DynamicImage) -> (u32, u32, Vec<u8>) {
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut rgb = ImageBuffer::new(width, height);

    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = f32::from(pixel[3]) / 255.0;
        let red = blend_channel(pixel[0], alpha);
        let green = blend_channel(pixel[1], alpha);
        let blue = blend_channel(pixel[2], alpha);
        rgb.put_pixel(x, y, Rgb([red, green, blue]));
    }

    (width, height, rgb.into_raw())
}

/// 把单个颜色通道与白色背景混合。
fn blend_channel(channel: u8, alpha: f32) -> u8 {
    (f32::from(channel) * alpha + 255.0 * (1.0 - alpha)).round() as u8
}

/// 检查尺寸是否能安全参与布局计算。
fn is_positive_finite(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

#[cfg(test)]
mod tests {
    use super::{test_pages_to_pdf, EffectivePaper, PdfDocument};
    use printpdf::PdfParseOptions;

    #[test]
    fn shrink_image_pdf_has_natural_dimensions_even_on_larger_paper() {
        use print_bridge_core::profiles::Scale;
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("label.png");
        image::RgbImage::new(406, 203).save(&image).unwrap();
        let out = dir.path().join("label.pdf");
        let paper = EffectivePaper {
            width_mm: 210.,
            height_mm: 297.,
        };
        for auto in [false, true] {
            super::scaled_image_to_pdf(&image, &paper, &out, Scale::Shrink, auto).unwrap();
            let doc = PdfDocument::parse(
                &std::fs::read(&out).unwrap(),
                &PdfParseOptions::default(),
                &mut Vec::new(),
            )
            .unwrap();
            let page = &doc.pages[0].media_box;
            assert!((page.width.0 - 144.).abs() < 0.001);
            assert!((page.height.0 - 72.).abs() < 0.001);
        }
    }

    #[test]
    fn duplex_test_page_identifies_the_back_and_top() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.pdf");
        let paper = EffectivePaper {
            width_mm: 210.,
            height_mm: 297.,
        };
        super::calibration_pdf(&paper, "Label", false, true, &path).unwrap();
        let doc = lopdf::Document::load(path).unwrap();
        assert_eq!(doc.get_pages().len(), 2);
        assert!(doc.extract_text(&[2]).unwrap().contains("BACK / TOP"));
    }

    #[test]
    fn calibration_pdf_preserves_requested_paper_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.pdf");

        for (width_mm, height_mm, small_text) in [
            (230.0, 140.0, true),
            (140.0, 230.0, true),
            (50.0, 50.0, false),
            (60.0, 40.0, false),
            (210.0, 297.0, true),
        ] {
            let paper = EffectivePaper {
                width_mm,
                height_mm,
            };
            test_pages_to_pdf(&paper, "标签打印机", false, &path).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            let text = lopdf::Document::load_mem(&bytes)
                .unwrap()
                .extract_text(&[1])
                .unwrap();
            assert!(text.contains("标签打印机"));
            assert!(text.contains("打印测试"));
            assert_eq!(text.contains("8 pt"), small_text);
            let doc =
                PdfDocument::parse(&bytes, &PdfParseOptions::default(), &mut Vec::new()).unwrap();

            assert_eq!(doc.pages.len(), 1);
            let page = &doc.pages[0];
            // 校准页的 MediaBox 必须保留实际纸张宽高。
            // printpdf 将 MediaBox 四舍五入为整数 pt，允许半个 pt 的序列化误差。
            assert!(
                (f64::from(page.media_box.width.0) - width_mm * 72.0 / 25.4).abs() < 0.51,
                "width: {} pt for {width_mm} mm",
                page.media_box.width.0
            );
            assert!(
                (f64::from(page.media_box.height.0) - height_mm * 72.0 / 25.4).abs() < 0.51,
                "height: {} pt for {height_mm} mm",
                page.media_box.height.0
            );
        }
    }
}
