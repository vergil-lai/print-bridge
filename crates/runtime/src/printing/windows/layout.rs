//! 坐标以可打印区域左上角为原点。PDFium 报告的页面尺寸已包含 PDF 自身的旋转。
#[derive(Debug, PartialEq, serde::Serialize)]
pub(super) struct Layout {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub rotate: i32,
}

impl Layout {
    /// 每行使用 32 位 BGRx 像素，限制单块缓冲区为 16 MiB。
    pub fn band_rows(&self) -> Option<i32> {
        const PIXELS: i32 = 16 * 1024 * 1024 / 4;
        let rows = PIXELS.checked_div(self.width)?.min(self.height);
        (rows > 0).then_some(rows)
    }
}

#[derive(Clone, Copy, serde::Serialize)]
pub(super) struct Device {
    pub physical: [i32; 2],
    pub printable: [i32; 2],
    pub offset: [i32; 2],
    pub dpi: [i32; 2],
}

impl Device {
    /// 按各轴 DPI 等比适配可打印区域，并仅在方向不一致时旋转一次。
    pub fn fit(self, [mut w, mut h]: [f64; 2]) -> Option<Layout> {
        if self
            .physical
            .into_iter()
            .chain(self.printable)
            .chain(self.dpi)
            .any(|v| v <= 0)
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            return None;
        }
        let [dx, dy] = self.dpi.map(f64::from);
        let [pw, ph] = self.physical.map(f64::from);
        let [aw, ah] = self.printable.map(f64::from);
        let rotate = if w != h && (pw / dx - ph / dy).abs() > 0.01 && (w > h) != (pw / dx > ph / dy)
        {
            std::mem::swap(&mut w, &mut h);
            1
        } else {
            0
        };
        let scale = (aw / dx / w).min(ah / dy / h);
        let width = (w * scale * dx).round() as i32;
        let height = (h * scale * dy).round() as i32;
        if width < 1 || height < 1 {
            return None;
        }
        // 尽量对齐物理纸张中心。硬边距不对称时将页面移回可打印区。
        let origin = |axis: usize, size: i32| {
            ((self.physical[axis] - size) / 2 - self.offset[axis])
                .clamp(0, self.printable[axis] - size)
        };
        Some(Layout {
            x: origin(0, width),
            y: origin(1, height),
            width,
            height,
            rotate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bitmap_bands_bound_large_pages_without_downsampling() {
        let rows = |width, height| {
            Layout {
                x: 0,
                y: 0,
                width,
                height,
                rotate: 0,
            }
            .band_rows()
        };
        assert_eq!(rows(160, 100), Some(100));
        assert_eq!(rows(4096, 1025), Some(1024));
        assert_eq!(rows(4_194_304, 2), Some(1));
        assert_eq!(rows(4_194_305, 2), None);
        assert_eq!(rows(0, 1), None);
        assert_eq!(rows(1, 0), None);
    }

    const A4: Device = Device {
        physical: [2100, 2970],
        printable: [2000, 2800],
        offset: [60, 100],
        dpi: [254, 254],
    };

    #[test]
    fn rotates_only_when_effective_orientation_differs() {
        let portrait = A4.fit([210., 297.]).unwrap();
        assert_eq!(
            portrait,
            Layout {
                x: 0,
                y: 0,
                width: 1980,
                height: 2800,
                rotate: 0
            }
        );
        assert_eq!(
            A4.fit([297., 210.]),
            Some(Layout {
                rotate: 1,
                ..portrait
            })
        );
        assert_eq!(A4.fit([50., 50.]).unwrap().rotate, 0);
    }

    #[test]
    fn fits_using_physical_units_and_non_square_pixels() {
        let d = Device {
            physical: [4200, 2970],
            printable: [4000, 2800],
            offset: [100, 85],
            dpi: [508, 254],
        };
        assert_eq!(
            d.fit([100., 100.]),
            Some(Layout {
                x: 0,
                y: 400,
                width: 4000,
                height: 2000,
                rotate: 0
            })
        );
        assert_eq!(d.fit([210., 297.]).unwrap().rotate, 0);
        assert_eq!(A4.fit([0., 1.]), None);
        assert_eq!(A4.fit([1., f64::NAN]), None);
        assert_eq!(
            Device {
                dpi: [0, 300],
                ..A4
            }
            .fit([1., 1.]),
            None
        );
    }
}
