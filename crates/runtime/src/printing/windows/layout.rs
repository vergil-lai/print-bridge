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

use print_bridge_core::profiles::Scale;
impl Device {
    /// 根据 PDF 点数和各轴 DPI 计算布局，定位测试按原尺寸输出。
    pub fn layout(
        self,
        [mut w, mut h]: [f64; 2],
        mode: Scale,
        auto_rotate: bool,
    ) -> Option<Layout> {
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
        let rotate = if auto_rotate
            && w != h
            && (pw / dx - ph / dy).abs() > 0.01
            && (w > h) != (pw / dx > ph / dy)
        {
            std::mem::swap(&mut w, &mut h);
            1
        } else {
            0
        };
        let fit = (aw / dx / w).min(ah / dy / h);
        let scale = match mode {
            Scale::Actual => 1.0 / 72.0,
            Scale::Fit => fit,
            Scale::Shrink => fit.min(1.0 / 72.0),
        };
        let width = (w * scale * dx).round() as i32;
        let height = (h * scale * dy).round() as i32;
        if width < 1 || height < 1 {
            return None;
        }
        // 定位页允许硬边距裁切，不能为避开边距而移动十字中心。
        let origin = |axis: usize, size: i32| {
            let center = (self.physical[axis] - size) / 2 - self.offset[axis];
            if mode == Scale::Actual {
                center
            } else {
                center.clamp(0, self.printable[axis] - size)
            }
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
    fn alignment_keeps_physical_size_and_center_despite_hard_margins() {
        let points = [210., 297.].map(|mm| mm * 72. / 25.4);
        let portrait = A4.layout(points, Scale::Actual, true).unwrap();
        assert_eq!(
            portrait,
            Layout {
                x: -60,
                y: -100,
                width: 2100,
                height: 2970,
                rotate: 0
            }
        );
        assert_eq!(
            A4.layout([points[1], points[0]], Scale::Actual, true),
            Some(Layout {
                rotate: 1,
                ..portrait
            })
        );
        let device = Device {
            physical: [4200, 2970],
            dpi: [508, 254],
            ..A4
        };
        assert_eq!(
            device.layout(points, Scale::Actual, true).unwrap().width,
            4200
        );
    }

    #[test]
    fn shrink_never_enlarges() {
        let forced = A4.layout([144., 72.], Scale::Shrink, false).unwrap();
        assert_eq!((forced.width, forced.height, forced.rotate), (508, 254, 0));
        let auto = A4.layout([144., 72.], Scale::Shrink, true).unwrap();
        assert_eq!((auto.width, auto.height, auto.rotate), (254, 508, 1));
        assert_eq!(
            A4.layout([72., 72.], Scale::Shrink, true),
            A4.layout([72., 72.], Scale::Actual, true)
        );
        assert_eq!(
            A4.layout([2000., 3000.], Scale::Shrink, true),
            A4.layout([2000., 3000.], Scale::Fit, true)
        );
    }
    #[test]
    fn rotates_only_when_effective_orientation_differs() {
        let portrait = A4.layout([210., 297.], Scale::Fit, true).unwrap();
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
            A4.layout([297., 210.], Scale::Fit, true),
            Some(Layout {
                rotate: 1,
                ..portrait
            })
        );
        assert_eq!(A4.layout([50., 50.], Scale::Fit, true).unwrap().rotate, 0);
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
            d.layout([100., 100.], Scale::Fit, true),
            Some(Layout {
                x: 0,
                y: 400,
                width: 4000,
                height: 2000,
                rotate: 0
            })
        );
        assert_eq!(d.layout([210., 297.], Scale::Fit, true).unwrap().rotate, 0);
        assert_eq!(A4.layout([0., 1.], Scale::Fit, true), None);
        assert_eq!(A4.layout([1., f64::NAN], Scale::Fit, true), None);
        assert_eq!(
            Device {
                dpi: [0, 300],
                ..A4
            }
            .layout([1., 1.], Scale::Fit, true),
            None
        );
    }
}
