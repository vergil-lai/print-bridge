//! 仅在单任务子进程的主线程调用。签名与随包 PDFium 161.0.8218.0 的头文件一致。
//! 该版本的 FPDF_RenderPage 返回 FPDF_BOOL，旧版返回 void 的绑定不能检测失败。
use super::{command_error, PrintResult};
use libloading::Library;
use std::{
    ffi::{c_char, c_ulong, c_void},
    path::Path,
    ptr,
};

const FPDF_ANNOT: i32 = 1;
const FPDF_PRINTING: i32 = 0x800;

type Handle = *mut c_void;
type RenderPage = unsafe extern "system" fn(Handle, Handle, i32, i32, i32, i32, i32, i32) -> i32;

// PDFium 8218 的 FPDF_FORMFILLINFO v1 包含 15 个回调和一个 JS 平台指针。
// 无交互打印不安装回调或 JS 平台，结构体在表单环境退出前保持有效。
#[repr(C)]
struct FormFillInfo {
    version: i32,
    callbacks: [Handle; 16],
}

macro_rules! bind {
    ($library:ident,$name:ident) => {
        *unsafe { $library.get(stringify!($name).as_bytes()) }
            .map_err(|e| command_error(stringify!($name), e.to_string()))?
    };
}

// fpdf_progressive.h 的 IFSDK_PAUSE v1。使用有完成状态的接口检测位图渲染失败。
#[repr(C)]
struct Pause {
    version: i32,
    need_to_pause: extern "C" fn(*mut Pause) -> i32,
    user: Handle,
}

/// 子进程同步渲染当前块，无需让出界面线程。
extern "C" fn never_pause(_: *mut Pause) -> i32 {
    0
}

pub(super) struct Document {
    // PDFium 借用文件字节直到 CloseDocument。先关闭所有句柄，最后卸载 DLL。
    _bytes: Vec<u8>,
    _library: Library,
    handle: Handle,
    pub count: i32,

    destroy: unsafe extern "system" fn(),
    close: unsafe extern "system" fn(Handle),
    load_page: unsafe extern "system" fn(Handle, i32) -> Handle,
    close_page: unsafe extern "system" fn(Handle),
    width: unsafe extern "system" fn(Handle) -> f32,
    height: unsafe extern "system" fn(Handle) -> f32,

    render: RenderPage,
}

pub(super) struct Page<'a> {
    document: &'a Document,
    handle: Handle,
}

impl Document {
    /// 加载随包引擎并验证文档可打印，持有文档所借用的内存。
    pub fn open(dll: &Path, path: &Path) -> PrintResult<Self> {
        let bytes = std::fs::read(path).map_err(|e| command_error("read PDF", e.to_string()))?;
        if !dll.is_absolute() {
            return Err(command_error("PDFium", "absolute DLL path required".into()));
        }
        // 只加载应用安装目录的固定文件。函数指针不超出 Library 的生命周期。
        let library = unsafe { Library::new(dll) }
            .map_err(|e| command_error("load pdfium.dll", e.to_string()))?;
        let init: unsafe extern "system" fn() = bind!(library, FPDF_InitLibrary);
        let load: unsafe extern "system" fn(*const c_void, usize, *const c_char) -> Handle =
            bind!(library, FPDF_LoadMemDocument64);
        let last_error: unsafe extern "system" fn() -> c_ulong = bind!(library, FPDF_GetLastError);
        let permissions: unsafe extern "system" fn(Handle) -> c_ulong =
            bind!(library, FPDF_GetDocPermissions);
        let pages: unsafe extern "system" fn(Handle) -> i32 = bind!(library, FPDF_GetPageCount);
        let form_type: unsafe extern "system" fn(Handle) -> i32 = bind!(library, FPDF_GetFormType);
        let mut doc = Self {
            destroy: bind!(library, FPDF_DestroyLibrary),
            close: bind!(library, FPDF_CloseDocument),
            load_page: bind!(library, FPDF_LoadPage),
            close_page: bind!(library, FPDF_ClosePage),
            width: bind!(library, FPDF_GetPageWidthF),
            height: bind!(library, FPDF_GetPageHeightF),

            render: bind!(library, FPDF_RenderPage),
            handle: ptr::null_mut(),
            count: 0,

            _bytes: bytes,
            _library: library,
        };
        unsafe {
            init();
            doc.handle = load(doc._bytes.as_ptr().cast(), doc._bytes.len(), ptr::null());
            if doc.handle.is_null() {
                return Err(command_error(
                    "FPDF_LoadMemDocument64",
                    format!("PDFium error {}", last_error()),
                ));
            }
            if permissions(doc.handle) & 4 == 0 {
                return Err(command_error(
                    "PDFium",
                    "document disallows printing".into(),
                ));
            }
            doc.count = pages(doc.handle);
            if doc.count < 1 {
                return Err(command_error("PDFium", "document has no pages".into()));
            }
            match form_type(doc.handle) {
                0 => {}
                1 => doc.prepare_forms()?,
                _ => return Err(command_error("PDFium", "XFA forms are unsupported".into())),
            }
        }
        Ok(doc)
    }

    /// 先让原文档的表单环境生成字段外观，再导入新文档以保留继承的尺寸和资源。
    fn prepare_forms(&mut self) -> PrintResult<()> {
        let library = &self._library;
        let init: unsafe extern "system" fn(Handle, *mut FormFillInfo) -> Handle =
            bind!(library, FPDFDOC_InitFormFillEnvironment);
        let exit: unsafe extern "system" fn(Handle) =
            bind!(library, FPDFDOC_ExitFormFillEnvironment);
        let after: unsafe extern "system" fn(Handle, Handle) = bind!(library, FORM_OnAfterLoadPage);
        let before: unsafe extern "system" fn(Handle, Handle) =
            bind!(library, FORM_OnBeforeClosePage);
        let create: unsafe extern "system" fn() -> Handle = bind!(library, FPDF_CreateNewDocument);
        let import: unsafe extern "system" fn(Handle, Handle, *const i32, c_ulong, i32) -> i32 =
            bind!(library, FPDF_ImportPagesByIndex);
        let flatten: unsafe extern "system" fn(Handle, i32) -> i32 =
            bind!(library, FPDFPage_Flatten);
        let mut info = FormFillInfo {
            version: 1,
            callbacks: [ptr::null_mut(); 16],
        };
        let env = unsafe { init(self.handle, &mut info) };
        if env.is_null() {
            return Err(command_error(
                "PDFium",
                "cannot initialize form environment".into(),
            ));
        }
        let result = (0..self.count).try_for_each(|index| {
            let page = self.page(index)?;
            unsafe { after(page.handle, env) };
            let result = page.check_appearances(env, index);
            unsafe { before(page.handle, env) };
            result
        });
        unsafe { exit(env) };
        result?;

        let copy = unsafe { create() };
        if copy.is_null() {
            return Err(command_error(
                "FPDF_CreateNewDocument",
                "cannot create print document".into(),
            ));
        }
        if unsafe { import(copy, self.handle, ptr::null(), 0, 0) } == 0 {
            unsafe { (self.close)(copy) };
            return Err(command_error(
                "FPDF_ImportPagesByIndex",
                "cannot copy form pages".into(),
            ));
        }
        unsafe { (self.close)(self.handle) };
        self.handle = copy;
        // 展平会改写内容流。关闭页面，打印时重新加载，所有份数共用同一份结果。
        for index in 0..self.count {
            let page = self.page(index)?;
            if !matches!(unsafe { flatten(page.handle, 1) }, 1 | 2) {
                return Err(command_error(
                    "FPDFPage_Flatten",
                    format!("page {}", index + 1),
                ));
            }
        }
        Ok(())
    }

    /// 加载已准备好的打印页面。
    pub fn page(&self, index: i32) -> PrintResult<Page<'_>> {
        let handle = unsafe { (self.load_page)(self.handle, index) };
        if handle.is_null() {
            return Err(command_error(
                "FPDF_LoadPage",
                format!("page {}", index + 1),
            ));
        }
        Ok(Page {
            document: self,
            handle,
        })
    }
}

impl Drop for Document {
    /// 先关闭文档，再释放当前工作进程的 PDFium 实例。
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                (self.close)(self.handle);
            }
            (self.destroy)();
        }
    }
}

impl Page<'_> {
    /// 拒绝有值却没有正常外观流的可打印文本和选择框，避免静默丢失字段。
    fn check_appearances(&self, env: Handle, index: i32) -> PrintResult<()> {
        let library = &self.document._library;
        let count: unsafe extern "system" fn(Handle) -> i32 =
            bind!(library, FPDFPage_GetAnnotCount);
        let get: unsafe extern "system" fn(Handle, i32) -> Handle =
            bind!(library, FPDFPage_GetAnnot);
        let close: unsafe extern "system" fn(Handle) = bind!(library, FPDFPage_CloseAnnot);
        let flags: unsafe extern "system" fn(Handle) -> i32 = bind!(library, FPDFAnnot_GetFlags);
        let field_type: unsafe extern "system" fn(Handle, Handle) -> i32 =
            bind!(library, FPDFAnnot_GetFormFieldType);
        let value: unsafe extern "system" fn(Handle, Handle, *mut u16, c_ulong) -> c_ulong =
            bind!(library, FPDFAnnot_GetFormFieldValue);
        let appearance: unsafe extern "system" fn(Handle, i32, *mut u16, c_ulong) -> c_ulong =
            bind!(library, FPDFAnnot_GetAP);
        const HIDDEN: i32 = 2;
        const PRINT: i32 = 4;
        let total = unsafe { count(self.handle) };
        if total < 0 {
            return Err(command_error(
                "FPDFPage_GetAnnotCount",
                format!("page {}", index + 1),
            ));
        }
        for i in 0..total {
            let annot = unsafe { get(self.handle, i) };
            if annot.is_null() {
                return Err(command_error(
                    "FPDFPage_GetAnnot",
                    format!("page {}", index + 1),
                ));
            }
            // 复选框和单选框通过状态字典选择外观，不能用单个文本流的长度判断。
            let missing = unsafe {
                flags(annot) & (HIDDEN | PRINT) == PRINT
                    && matches!(field_type(env, annot), 4..=6)
                    && value(env, annot, ptr::null_mut(), 0) != 2
                    && appearance(annot, 0, ptr::null_mut(), 0) <= 2
            };
            unsafe { close(annot) };
            if missing {
                return Err(command_error(
                    "PDFium",
                    format!("missing printable form appearance on page {}", index + 1),
                ));
            }
        }
        Ok(())
    }

    /// 读取包含文档自身旋转的有效页面尺寸，单位为点。
    pub fn size(&self) -> [f64; 2] {
        unsafe {
            [
                (self.document.width)(self.handle) as f64,
                (self.document.height)(self.handle) as f64,
            ]
        }
    }
    /// 按打印布局将内容和可打印批注绘制到设备上下文。
    pub fn render(&self, dc: Handle, layout: &super::layout::Layout) -> PrintResult<()> {
        let ok = unsafe {
            (self.document.render)(
                dc,
                self.handle,
                layout.x,
                layout.y,
                layout.width,
                layout.height,
                layout.rotate,
                FPDF_PRINTING | FPDF_ANNOT,
            )
        };
        if ok == 0 {
            return Err(command_error("FPDF_RenderPage", "render failed".into()));
        }
        Ok(())
    }
    /// 保持整页变换不变，只平移裁剪窗口。每块提交成功后才能重用像素内存。
    pub fn render_bands(
        &self,
        layout: &super::layout::Layout,
        mut write: impl FnMut(i32, i32, &[u32]) -> PrintResult<()>,
    ) -> PrintResult<()> {
        let rows = layout
            .band_rows()
            .ok_or_else(|| command_error("bitmap", "invalid bitmap size".into()))?;
        let library = &self.document._library;
        let create: unsafe extern "system" fn(i32, i32, i32, Handle, i32) -> Handle =
            bind!(library, FPDFBitmap_CreateEx);
        let destroy: unsafe extern "system" fn(Handle) = bind!(library, FPDFBitmap_Destroy);
        let start: unsafe extern "system" fn(
            Handle,
            Handle,
            i32,
            i32,
            i32,
            i32,
            i32,
            i32,
            *mut Pause,
        ) -> i32 = bind!(library, FPDF_RenderPageBitmap_Start);
        let resume: unsafe extern "system" fn(Handle, *mut Pause) -> i32 =
            bind!(library, FPDF_RenderPage_Continue);
        let close: unsafe extern "system" fn(Handle) = bind!(library, FPDF_RenderPage_Close);
        const BGRX: i32 = 3;
        const CONTINUE: i32 = 1;
        const DONE: i32 = 2;
        let mut pause = Pause {
            version: 1,
            need_to_pause: never_pause,
            user: ptr::null_mut(),
        };
        let mut pixels = vec![u32::MAX; (layout.width * rows) as usize];
        // 对半划分页面，避免很短的末块。预留至少四分之一的缓冲区供上下插值采样。
        let mut step = layout.height;
        if step > rows {
            while step > rows - rows / 4 {
                step = step / 2 + step % 2;
            }
        }
        // shortcut: 极端放大时采样范围可能超过重叠区，若需逐像素一致应改用整页渲染。
        let overlap = (rows - step) / 2;
        let mut y = 0;
        while y < layout.height {
            let height = step.min(layout.height - y);
            let skip = y.min(overlap);
            let render_height = skip + height + overlap.min(layout.height - y - height);
            let band = &mut pixels[..(layout.width * render_height) as usize];
            if y != 0 {
                band.fill(u32::MAX);
            }
            let bitmap = unsafe {
                create(
                    layout.width,
                    render_height,
                    BGRX,
                    band.as_mut_ptr().cast(),
                    layout.width * 4,
                )
            };
            if bitmap.is_null() {
                return Err(command_error(
                    "FPDFBitmap_CreateEx",
                    "cannot create print bitmap".into(),
                ));
            }
            let mut status = unsafe {
                start(
                    bitmap,
                    self.handle,
                    0,
                    skip - y,
                    layout.width,
                    layout.height,
                    layout.rotate,
                    FPDF_PRINTING | FPDF_ANNOT,
                    &mut pause,
                )
            };
            unsafe {
                while status == CONTINUE {
                    status = resume(self.handle, &mut pause);
                }
                close(self.handle);
                destroy(bitmap);
            }
            if status != DONE {
                return Err(command_error(
                    "FPDF_RenderPageBitmap_Start",
                    format!("render failed at row {y}, status {status}"),
                ));
            }
            let first = (skip * layout.width) as usize;
            write(
                y,
                height,
                &band[first..first + (layout.width * height) as usize],
            )?;
            y += height;
        }
        Ok(())
    }
}

impl Drop for Page<'_> {
    /// 在文档释放之前关闭当前页。
    fn drop(&mut self) {
        unsafe { (self.document.close_page)(self.handle) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printing::layout::Layout;
    use print_bridge_core::printing::RenderMode;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetPixel, PatBlt, SelectObject,
        WHITENESS,
    };

    static PDFIUM: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn pdf(objects: &[&str]) -> String {
        let count = objects.len() + 1;
        let mut data = String::from("%PDF-1.7\n");
        let mut xref = format!("xref\n0 {count}\n0000000000 65535 f \n");
        for (i, obj) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", data.len()));
            data.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
        }
        format!(
            "{data}{xref}trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
            data.len()
        )
    }

    fn stream(attributes: &str, content: &str) -> String {
        format!(
            "<< {attributes} /Length {} >>\nstream\n{content}endstream",
            content.len()
        )
    }

    fn fixture(size: [u16; 2], rotation: u16, content: &str) -> String {
        pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            &format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Rotate {rotation} /Resources <<>> /Contents 4 0 R >>",size[0],size[1]),
            &stream("",content),
        ])
    }

    fn acroform(appearance: &str) -> String {
        pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /NeedAppearances false >> >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources <<>> /Contents 6 0 R /Annots [4 0 R] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Amount) /V (Filled) /Rect [30 30 70 70] /F 4 /P 3 0 R /AP << /N 5 0 R >> >>",
            &stream("/Type /XObject /Subtype /Form /Resources <<>> /BBox [0 0 40 40]",appearance),
            &stream("","0 g 0 0 10 10 re f\n"),
        ])
    }

    // 四角定位块、左上方向标志和约 100 mm 标尺，均按页面百分比绘制。
    fn a4() -> String {
        // 第二页使用同一内容流，额外带有 PDF 自身的旋转。
        pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources <<>> /Contents 5 0 R >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Rotate 90 /Resources <<>> /Contents 5 0 R >>",
            &stream("", "q 5.95 0 0 8.42 0 0 cm 0 g\n\
            8 8 8 8 re 84 8 8 8 re 8 84 8 8 re 84 84 8 8 re f\n\
            23 75 10 10 re 26.2 48 47.6 4 re f Q\n"),
        ])
    }

    // 重新渲染实际输出，不能只检查页框。取样使用有界内存 DC。
    fn samples(page: &Page<'_>, width: i32, height: i32, points: &[(i32, i32)]) -> Vec<bool> {
        samples_in_mode(page, width, height, points, RenderMode::Hdc)
    }

    fn samples_in_mode(
        page: &Page<'_>,
        width: i32,
        height: i32,
        points: &[(i32, i32)],
        mode: RenderMode,
    ) -> Vec<bool> {
        let layout = Layout {
            x: 0,
            y: 0,
            width,
            height,
            rotate: 0,
        };
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            assert!(!dc.is_null());
            let bitmap = CreateBitmap(width, height, 1, 32, ptr::null());
            assert!(!bitmap.is_null());
            let old = SelectObject(dc, bitmap);
            assert!(!old.is_null());
            assert_ne!(PatBlt(dc, 0, 0, width, height, WHITENESS), 0);
            let result = super::super::gdi::render_page(page, dc, &layout, mode, height);
            let colors: Vec<_> = points.iter().map(|&(x, y)| GetPixel(dc, x, y)).collect();
            SelectObject(dc, old);
            DeleteObject(bitmap);
            DeleteDC(dc);
            result.unwrap();
            colors
                .into_iter()
                .map(|c| {
                    assert_ne!(c, u32::MAX);
                    (c & 0xff) < 128
                })
                .collect()
        }
    }

    fn assert_a4_content(page: &Page<'_>, quarter_turns: u8) {
        let landscape = quarter_turns % 2 == 1;
        let (w, h) = if landscape { (594, 420) } else { (420, 594) };
        let mut points = Vec::new();
        for (x, y) in [
            (12, 12),
            (88, 12),
            (12, 88),
            (88, 88),
            (28, 20),
            (72, 80),
            (72, 20),
            (28, 80),
        ] {
            let (x, y) = (0..quarter_turns).fold((x, y), |(x, y), _| (100 - y, x));
            points.push((x * w / 100, y * h / 100));
        }
        // 标尺穿过纸张中心，2 px/mm。
        points.extend((0..420).map(|n| if landscape { (w / 2, n) } else { (n, h / 2) }));
        let pixels = samples(page, w, h, &points);
        assert_eq!(
            pixels[..8],
            [true, true, true, true, true, false, false, false]
        );
        let length = pixels[8..].iter().filter(|&&black| black).count();
        assert!(
            (188..=203).contains(&length),
            "unexpected ruler length {length} px"
        );
    }

    #[test]
    fn printable_form_is_visible_on_first_and_subsequent_copies() {
        let _guard = PDFIUM.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("form.pdf");
        let original = acroform("0 g 0 0 40 40 re f\n");
        std::fs::write(&file, &original).unwrap();
        let doc = Document::open(&dll(), &file).unwrap();
        for _ in 0..2 {
            let page = doc.page(0).unwrap();
            assert_eq!(
                samples(&page, 100, 100, &[(50, 50), (5, 95), (5, 5)]),
                [true, true, false]
            );
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        drop(doc);
        // 外观流存在但内容为空时 PDFium 不会自动重建。
        std::fs::write(&file, acroform("")).unwrap();
        assert!(
            matches!(Document::open(&dll(),&file),Err(e) if e.to_string().contains("missing printable form appearance"))
        );
    }

    #[test]
    fn form_preserves_inherited_landscape_size_and_logo_and_draws_field_values() {
        let _guard = PDFIUM.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inherited.pdf");
        for need in [true, false] {
            let source=pdf(&[
                &format!("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /NeedAppearances {need} /DA (/Helv 14 Tf 0 g) /DR << /Font << /Helv 7 0 R >> >> >> >>"),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 160 100] /Resources << /XObject << /Logo 5 0 R >> >> >>",
                "<< /Type /Page /Parent 2 0 R /Contents 6 0 R /Annots [4 0 R] >>",
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (Amount) /V (1234) /Rect [20 30 80 70] /F 4 /P 3 0 R >>",
                &stream("/Type /XObject /Subtype /Form /Resources <<>> /BBox [0 0 10 10]","0 g 0 0 10 10 re f\n"),
                &stream("","/Logo Do\n"),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            ]);
            std::fs::write(&path, &source).unwrap();
            let doc = Document::open(&dll(), &path).unwrap();
            let field: Vec<_> = (30..70)
                .flat_map(|y| (20..80).map(move |x| (x, y)))
                .collect();
            for _ in 0..2 {
                let page = doc.page(0).unwrap();
                assert_eq!(page.size(), [160., 100.]);
                assert_eq!(samples(&page, 160, 100, &[(5, 95), (5, 5)]), [true, false]);
                let ink = samples(&page, 160, 100, &field)
                    .into_iter()
                    .filter(|v| *v)
                    .count();
                assert!(
                    (20..1000).contains(&ink),
                    "NeedAppearances={need}, ink={ink}"
                );
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    fn dll() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/desktop/src-tauri/resources/windows/pdfium.dll")
    }

    #[test]
    fn bundled_pdfium_renders_to_windows_dc() {
        let _guard = PDFIUM.lock().unwrap();
        let dll = dll();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("打印测试.pdf");
        std::fs::write(&file, b"not a PDF").unwrap();
        assert!(Document::open(&dir.path().join("missing.dll"), &file).is_err());
        assert!(Document::open(&dll, &file).is_err());
        std::fs::write(&file, fixture([120, 80], 90, "0 g 30 20 60 40 re f\n")).unwrap();
        let doc = Document::open(&dll, &file).unwrap();
        assert_eq!(doc.count, 1);
        let page = doc.page(0).unwrap();
        assert_eq!(page.size(), [80., 120.]);
        for mode in [RenderMode::Hdc, RenderMode::Bitmap] {
            assert_eq!(
                samples_in_mode(&page, 80, 120, &[(40, 60), (1, 1)], mode),
                [true, false]
            );
        }
    }

    #[test]
    fn rotated_interpolated_image_matches_full_page_across_bands() {
        let _guard = PDFIUM.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for size in [2, 300] {
            let path = dir.path().join("interpolate.pdf");
            let source = pdf(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595.2 841.92] /Resources << /XObject << /Image 5 0 R >> >> /Contents 4 0 R >>",
                &stream("", "q 595.2 0 0 841.92 0 0 cm /Image Do Q\n"),
                &stream(
                    &format!("/Type /XObject /Subtype /Image /Width {size} /Height {size} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /ASCIIHexDecode /Interpolate true"),
                    &format!("{}>\n", "0099".repeat(size * size / 2)),
                ),
            ]);
            std::fs::write(&path, source).unwrap();
            let doc = Document::open(&dll(), &path).unwrap();
            let page = doc.page(0).unwrap();
            let layout = Layout {
                x: 0,
                y: 0,
                width: 3508,
                height: 2480,
                rotate: 1,
            };
            let mut expected = vec![u32::MAX; (layout.width * layout.height) as usize];
            let library = &doc._library;
            unsafe {
                let create: libloading::Symbol<
                    unsafe extern "system" fn(i32, i32, i32, Handle, i32) -> Handle,
                > = library.get(b"FPDFBitmap_CreateEx").unwrap();
                let render: libloading::Symbol<
                    unsafe extern "system" fn(Handle, Handle, i32, i32, i32, i32, i32, i32),
                > = library.get(b"FPDF_RenderPageBitmap").unwrap();
                let destroy: libloading::Symbol<unsafe extern "system" fn(Handle)> =
                    library.get(b"FPDFBitmap_Destroy").unwrap();
                let bitmap = create(
                    layout.width,
                    layout.height,
                    3,
                    expected.as_mut_ptr().cast(),
                    layout.width * 4,
                );
                assert!(!bitmap.is_null());
                render(
                    bitmap,
                    page.handle,
                    0,
                    0,
                    layout.width,
                    layout.height,
                    layout.rotate,
                    FPDF_PRINTING | FPDF_ANNOT,
                );
                destroy(bitmap);
            }
            assert_ne!(expected[0], expected[expected.len() - 1]);
            let mut next = 0;
            let mut differences = 0;
            page.render_bands(&layout, |y, height, pixels| {
                assert_eq!(y, next);
                assert_eq!(pixels.len(), (height * layout.width) as usize);
                next += height;
                let start = (y * layout.width) as usize;
                differences += pixels
                    .iter()
                    .zip(&expected[start..])
                    .filter(|(a, b)| a != b)
                    .count();
                Ok(())
            })
            .unwrap();
            assert_eq!(next, layout.height);
            assert_eq!(differences, 0, "source size {size}");
        }
    }

    #[test]
    fn bitmap_bands_keep_page_coordinates_rotation_and_white_background() {
        let _guard = PDFIUM.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bands.pdf");
        // 4096 像素宽时每块最多容纳 1024 行，黑色条纹跨越两块，末块较短。
        std::fs::write(
            &path,
            fixture(
                [4096, 2049],
                0,
                "0 g 0 1020 4096 10 re f 0 2040 10 9 re f\n",
            ),
        )
        .unwrap();
        let doc = Document::open(&dll(), &path).unwrap();
        let page = doc.page(0).unwrap();
        let layout = Layout {
            x: 13,
            y: 17,
            width: 4096,
            height: 2049,
            rotate: 0,
        };
        let mut offsets = Vec::new();
        page.render_bands(&layout, |y, height, pixels| {
            offsets.push((y, height));
            for row in 0..height {
                let black = pixels[(row * 4096) as usize] & 0xff < 128;
                assert_eq!(
                    black,
                    (y + row) < 9 || (1019..1029).contains(&(y + row)),
                    "row {}",
                    y + row
                );
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(offsets, [(0, 513), (513, 513), (1026, 513), (1539, 510)]);
        let mut writes = 0;
        let error = page
            .render_bands(&layout, |_, _, _| {
                writes += 1;
                Err(command_error("StretchDIBits", "failed".into()))
            })
            .unwrap_err();
        assert_eq!(writes, 1);
        assert!(error.to_string().contains("StretchDIBits"));
        let rotated = Layout {
            x: 0,
            y: 0,
            width: 2049,
            height: 4096,
            rotate: 1,
        };
        page.render_bands(&rotated, |y, _, pixels| {
            assert!(pixels[1024] & 0xff < 128);
            assert_eq!(pixels[2048] & 0xff < 128, y == 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    #[ignore = "requires the Microsoft Print to PDF driver and running spooler"]
    fn microsoft_pdf_alternates_a4_orientation() {
        use super::super::{
            gdi, open_printer, read_driver_papers, validate_devmode, PaperInfo, PrintOptions,
        };
        use windows_sys::Win32::Graphics::Gdi::{
            DEVMODEW, DMORIENT_LANDSCAPE, DMORIENT_PORTRAIT, DM_ORIENTATION,
        };
        let _guard = PDFIUM.lock().unwrap();
        let dll = dll();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.pdf");
        std::fs::write(&path, a4()).unwrap();
        let printer = "Microsoft Print to PDF";
        let before = read_driver_papers(printer).unwrap();
        for orientation in [DMORIENT_PORTRAIT as i16, DMORIENT_LANDSCAPE as i16] {
            // 用驱动验证过的私有副本模拟两种用户默认值，不写回系统。
            let mut settings = open_printer(printer).unwrap();
            let mode = unsafe { &mut *settings.default_mode.as_mut_ptr().cast::<DEVMODEW>() };
            mode.dmFields |= DM_ORIENTATION;
            mode.Anonymous1.Anonymous1.dmOrientation = orientation;
            assert_eq!(
                validate_devmode(
                    settings.handle.0,
                    &settings.name,
                    &mut settings.default_mode
                ),
                1
            );
            let validated = unsafe { &*settings.default_mode.as_ptr().cast::<DEVMODEW>() };
            assert_eq!(
                unsafe { validated.Anonymous1.Anonymous1.dmOrientation },
                orientation
            );
            for index in 0..8 {
                let mode = if index < 4 {
                    RenderMode::Hdc
                } else {
                    RenderMode::Bitmap
                };
                let (width_mm, height_mm) = if index % 2 == 0 {
                    (210., 297.)
                } else {
                    (297., 210.)
                };
                let options = PrintOptions {
                    profile: None,
                    alignment_test: false,
                    duplex: Default::default(),
                    color_mode: Default::default(),
                    render_mode: mode,
                    printer_name: printer.into(),
                    copies: 1,
                    paper: PaperInfo {
                        id: "9".into(),
                        name: "A4".into(),
                        width_mm,
                        height_mm,
                    },
                };
                let output = dir.path().join(format!("output-{orientation}-{index}.pdf"));
                let input = Document::open(&dll, &path).unwrap();
                use crate::printing::transport::Event;
                let mut lifecycle = Vec::new();
                gdi::print_to(
                    &settings,
                    &input,
                    &options,
                    &mut |event| {
                        match event {
                            Event::Trace(_, _) => {}
                            _ => lifecycle.push(event),
                        }
                        Ok(())
                    },
                    Some(&output),
                    "test",
                )
                .unwrap();
                assert!(
                    matches!(lifecycle.as_slice(),[Event::Submitting(2),Event::JobStarted(id),Event::Submitted(confirmed)] if *id>0 && id==confirmed)
                );
                drop(input);
                // EndDoc 只表示提交，等待虚拟设备完成写入。
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                let printed = loop {
                    if let Ok(document) = Document::open(&dll, &output) {
                        break document;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "spooler did not produce PDF"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(150));
                };
                assert_eq!(printed.count, 2);
                // 横向纸上两页均为 90°，纵向纸上第二页再顺时针转一次。
                let turns = if index % 2 == 0 { [0, 2] } else { [1, 1] };
                for (page_index, rotation) in turns.into_iter().enumerate() {
                    let page = printed.page(page_index as i32).unwrap();
                    let [w, h] = page.size().map(|pt| pt * 25.4 / 72.);
                    assert!(
                        (w - width_mm).abs() < 1.0 && (h - height_mm).abs() < 1.0,
                        "output {w} x {h} mm"
                    );
                    assert_a4_content(&page, rotation);
                }
            }
        }
        assert_eq!(read_driver_papers(printer).unwrap(), before);
    }
}
