use super::{windows_physical_paper_dimensions, PaperInfo};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Match {
    Exact,
    Rotated,
}

/// 先按标称尺寸匹配，驱动返回的设备像素另行复验。
pub(super) fn candidate(request: &PaperInfo, paper: &PaperInfo) -> Option<Match> {
    let error = |w: f64, h: f64| {
        (request.width_mm - w)
            .abs()
            .max((request.height_mm - h).abs())
    };
    let direct = error(paper.width_mm, paper.height_mm);
    let rotated = error(paper.height_mm, paper.width_mm);
    if direct < 0.1 && direct <= rotated {
        Some(Match::Exact)
    } else if rotated < 0.1 {
        Some(Match::Rotated)
    } else {
        None
    }
}

/// 复验驱动物理尺寸，拒绝静默回退到反向纸张。
pub(super) fn verified(request: &PaperInfo, actual: (f64, f64)) -> bool {
    windows_physical_paper_dimensions(request.width_mm, request.height_mm, actual.0, actual.1)
        == Some((request.width_mm, request.height_mm))
}

/// DEVMODE 使用 1 表示纵向、2 表示横向。原生宽表单在纵向模式下也可能宽大于高。
pub(super) fn orientation(current: i16, direction: Match) -> Option<i16> {
    match (current, direction) {
        (_, Match::Exact) => Some(current),
        (1, Match::Rotated) => Some(2),
        (2, Match::Rotated) => Some(1),
        _ => None,
    }
}

/// 驱动显式返回宽高时，零编号也可以代表已注册的合法自定义表单。
pub(super) fn valid_kind(kind: i16, dimensions: Option<(i16, i16)>, paper: &PaperInfo) -> bool {
    if kind != 0 {
        return kind > 0;
    }
    let Some((width, height)) = dimensions else {
        return false;
    };
    if width <= 0 || height <= 0 {
        return false;
    }
    let (w, h) = (f64::from(width) / 10., f64::from(height) / 10.);
    let matches =
        |a: f64, b: f64| (a - paper.width_mm).abs() < 0.1 && (b - paper.height_mm).abs() < 0.1;
    matches(w, h) || matches(h, w)
}

/// 保留唯一的标准纸型编号，其余用表单名和标称尺寸区分，不依赖枚举顺序。
pub(super) fn assign_form_ids(forms: &mut Vec<PaperInfo>) {
    use std::collections::{HashMap, HashSet};
    let mut counts = HashMap::new();
    for form in forms.iter() {
        *counts.entry(form.id.clone()).or_insert(0usize) += 1;
    }
    let mut seen = HashSet::new();
    forms.retain_mut(|form| {
        if counts[&form.id] > 1 || !matches!(form.id.parse::<u16>(), Ok(1..=255)) {
            // 同一注册表单随驱动默认方向交换宽高时，选择器 ID 保持不变。
            let short = form.width_mm.min(form.height_mm);
            let long = form.width_mm.max(form.height_mm);
            form.id = format!("form:{}:{short}x{long}:{}", form.id, form.name);
        }
        seen.insert(form.id.clone())
    });
}

/// 只有驱动确认单份或明确只支持一份，才能在应用层循环整份文档。
pub(super) fn repetitions(
    requested: u16,
    driver: Option<i16>,
    ordered: bool,
    single_only: bool,
) -> Option<u16> {
    match (requested, driver) {
        (0, _) => None,
        (_, Some(1)) => Some(requested),
        (_, Some(n)) if n > 0 && n as u16 == requested && ordered => Some(1),
        (_, None) if single_only => Some(requested),
        _ => None,
    }
}

/// 应用负责份数时，双面奇数页文档在两份之间补一个空白背面。
pub(super) fn page_order(
    pages: i32,
    copies: u16,
    double_sided: bool,
) -> impl Iterator<Item = (u16, Option<i32>)> {
    (0..copies).flat_map(move |copy| {
        let pad = double_sided && pages % 2 == 1 && copy + 1 < copies;
        (0..pages)
            .map(move |index| (copy, Some(index)))
            .chain(pad.then_some((copy, None)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn paper(w: f64, h: f64) -> PaperInfo {
        PaperInfo {
            id: "9".into(),
            name: "A4".into(),
            width_mm: w,
            height_mm: h,
        }
    }

    #[test]
    fn prefers_exact_then_swapped_in_both_directions() {
        let tall = paper(210., 297.);
        let wide = paper(297., 210.);
        assert_eq!(candidate(&wide, &tall), Some(Match::Rotated));
        assert_eq!(candidate(&tall, &wide), Some(Match::Rotated));
        assert_eq!(
            [&tall, &wide]
                .into_iter()
                .filter_map(|p| candidate(&wide, p))
                .min(),
            Some(Match::Exact)
        );
        assert_eq!(orientation(1, Match::Rotated), Some(2));
        assert_eq!(orientation(2, Match::Rotated), Some(1));
        assert_eq!(orientation(0, Match::Rotated), None);
    }

    #[test]
    fn closest_orientation_wins_even_when_both_fit_the_tolerance() {
        for side in [100.09, 100.1, 100.11] {
            let form = paper(100., side);
            let request = paper(side, 100.);
            assert_eq!(candidate(&request, &form), Some(Match::Rotated));
            assert_eq!(candidate(&form, &request), Some(Match::Rotated));
            assert_eq!(candidate(&form, &form), Some(Match::Exact));
        }
        assert_eq!(
            candidate(&paper(100., 100.), &paper(100.01, 99.99)),
            Some(Match::Exact)
        );
    }

    #[test]
    fn preserves_native_wide_and_square_labels() {
        for p in [paper(100., 50.), paper(50., 50.)] {
            assert_eq!(candidate(&p, &p), Some(Match::Exact));
            assert_eq!(orientation(1, Match::Exact), Some(1));
        }
    }

    #[test]
    fn does_not_accept_missing_forms_or_silent_driver_fallback() {
        let p = paper(297., 210.);
        assert_eq!(candidate(&p, &paper(297.09, 210.)), Some(Match::Exact));
        assert_eq!(candidate(&p, &paper(297.11, 210.)), None);
        assert_eq!(candidate(&p, &paper(100., 150.)), None);
        assert!(verified(&p, (296.8, 210.2)));
        assert!(!verified(&p, (210., 297.)));
        assert!(!verified(&p, (298., 210.)));
        assert!(!verified(&paper(50., 50.5), (50.5, 50.)));
    }

    #[test]
    fn explicit_dimensions_allow_zero_only_for_a_matching_registered_form() {
        let form = paper(100., 150.);
        assert!(valid_kind(0, Some((1000, 1500)), &form));
        assert!(valid_kind(0, Some((1500, 1000)), &form));
        assert!(!valid_kind(0, None, &form));
        assert!(!valid_kind(0, Some((1000, 0)), &form));
        assert!(!valid_kind(0, Some((2100, 2970)), &form));
        assert!(!valid_kind(-1, Some((1000, 1500)), &form));
        assert!(valid_kind(9, None, &paper(210., 297.)));
    }

    #[test]
    fn form_ids_survive_reordering_and_select_the_correct_dimensions() {
        let mut forms = vec![
            paper(210., 297.),
            paper(100., 150.),
            paper(50., 30.),
            paper(60., 40.),
            paper(25., 40.),
            paper(80., 50.),
        ];
        for (p, kind) in forms.iter_mut().zip(["9", "256", "256", "0", "7", "7"]) {
            p.id = kind.into();
        }
        let mut reverse = forms.clone();
        reverse.reverse();
        assign_form_ids(&mut forms);
        assign_form_ids(&mut reverse);
        assert_eq!(forms[0].id, "9");
        for form in &forms {
            assert_eq!(reverse.iter().find(|p| p.id == form.id), Some(form));
            assert_eq!(forms.iter().filter(|p| p.id == form.id).count(), 1);
        }
        assert_ne!(forms[3].id, "0");
        let mut rotated = vec![paper(40., 60.)];
        rotated[0].id = "0".into();
        assign_form_ids(&mut rotated);
        assert_eq!(rotated[0].id, forms[3].id);
    }

    #[test]
    fn never_assumes_missing_copy_fields_mean_one_copy() {
        assert_eq!(repetitions(3, Some(3), true, false), Some(1));
        assert_eq!(repetitions(3, Some(1), false, false), Some(3));
        assert_eq!(repetitions(3, Some(2), true, false), None);
        assert_eq!(repetitions(3, Some(0), true, false), None);
        assert_eq!(repetitions(3, None, true, false), None);
        assert_eq!(repetitions(3, None, true, true), Some(3));
        assert_eq!(repetitions(3, Some(2), true, true), None);
        assert_eq!(repetitions(0, Some(1), true, false), None);
    }

    #[test]
    fn uncollated_multi_page_jobs_require_a_verified_single_copy() {
        assert_eq!(repetitions(2, Some(2), false, false), None);
        assert_eq!(repetitions(2, Some(2), true, false), Some(1));
        let loops = repetitions(2, Some(1), false, false).unwrap();
        assert_eq!(
            page_order(2, loops, true).collect::<Vec<_>>(),
            [(0, Some(0)), (0, Some(1)), (1, Some(0)), (1, Some(1))]
        );
    }

    #[test]
    fn duplex_pads_only_between_odd_page_copies() {
        assert_eq!(
            page_order(1, 2, true).collect::<Vec<_>>(),
            [(0, Some(0)), (0, None), (1, Some(0))]
        );
        assert_eq!(page_order(3, 2, false).count(), 6);
        assert_eq!(page_order(3, 1, true).count(), 3);
    }
}
