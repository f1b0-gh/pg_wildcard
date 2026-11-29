// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::core::verify::Matcher;

const NOON: i64 = 12 * 3_600_000_000;
const END: i64 = 13 * 3_600_000_000;
const REGEX: Kind = Kind::Regex {
    case_insensitive: false,
};

#[test]
fn noon_window_intersects_grams_and_preserves_exact_rows() {
    // Each row names its data file and global group ordinal. The final file
    // arrived after indexing and has no group entry in the sidecar.
    let rows = [
        ("before", 0, Some(NOON - 1), Some("target1")),
        ("mixed", 1, Some(NOON - 2), Some("ordinary")),
        ("mixed", 1, Some(NOON), Some("target2")),
        ("mixed", 1, Some(NOON), None),
        ("mixed", 2, Some(NOON + 4), Some("other3")),
        ("mixed", 3, Some(END), Some("target4")),
        ("unknown-bounds", 4, None, Some("none5")),
        (
            "unknown-bounds",
            4,
            Some(NOON + 5),
            Some("overlong target6"),
        ),
        ("after", 5, Some(END + 1), Some("target7")),
        ("new", 6, Some(END - 1), Some("target8")),
    ];
    let mut grams = NgramIndexBuilder::new(&[View::Raw], 8);
    let mut groups = Vec::new();
    for (file, ordinal, bounds) in [
        (0, 0, Some((NOON - 1, NOON - 1))),
        (1, 0, Some((NOON - 2, NOON))),
        (1, 1, Some((NOON + 4, NOON + 4))),
        (1, 2, Some((END, END))),
        (2, 0, None),
        (3, 0, Some((END + 1, END + 1))),
    ] {
        let index = grams.add_file(&groups.len().to_string());
        for &(_, group, _, text) in &rows {
            if group == index
                && let Some(text) = text
            {
                grams.add_value(index, text.as_bytes());
            }
        }
        groups.push(Group {
            file,
            ordinal,
            bounds,
        });
    }
    let files = [
        ("before", 1),
        ("mixed", 3),
        ("unknown-bounds", 1),
        ("after", 1),
    ]
    .map(|(path, groups)| DataFile {
        path: path.into(),
        groups,
    });
    let binding = Binding {
        guard: "event_time".into(),
        guard_type: GuardType::TimestampUsUtc,
        ..binding()
    };
    let idx = GroupIndex::new(binding.clone(), files.into(), groups, grams.finish(), 8).unwrap();
    let window = EventTimeWindow {
        field: EventTimeField::TimestampUsUtc(binding.guard_field_id),
        start_us: NOON,
        end_us: END,
    };
    for (pattern, ranges) in [
        ("target[0-9]", vec![(NOON - 2, NOON)]),
        ("[0-9]", vec![(NOON - 2, NOON), (NOON + 4, NOON + 4)]),
    ] {
        let matcher = Matcher::new(REGEX, pattern, View::Raw).unwrap();
        let scan = |plan: Option<&Plan>| {
            rows.iter()
                .enumerate()
                .filter_map(|(id, &(path, _, tick, text))| {
                    let tick = tick?;
                    let guarded = plan
                        .filter(|p| !p.full_scan)
                        .and_then(|p| p.files.iter().find(|f| f.path == path))
                        .and_then(|f| f.ranges.as_ref());
                    ((NOON..END).contains(&tick)
                        && matcher.is_match(text?.as_bytes())
                        && guarded
                            .is_none_or(|r| r.iter().any(|&(lo, hi)| (lo..=hi).contains(&tick))))
                    .then_some(id)
                })
                .collect::<Vec<_>>()
        };
        for limit in [ranges.len(), 0] {
            let budget = PlanBudget {
                ranges: limit,
                ..PlanBudget::default()
            };
            let plan = idx
                .plan_windowed(&binding, REGEX, pattern, View::Raw, window, budget)
                .unwrap();
            assert_eq!(plan.full_scan, limit == 0);
            if !plan.full_scan {
                assert_eq!(plan.files[0].ranges, Some(vec![]));
                assert_eq!(plan.files[1].ranges.as_ref(), Some(&ranges));
                assert_eq!(plan.files[2].ranges, None);
                assert_eq!(plan.files[3].ranges, Some(vec![]));
            }
            assert_eq!(scan(Some(&plan)), scan(None), "{pattern} {limit}");
        }
    }
}

#[test]
fn integer_clock_validates_event_field_and_compares_signed_extrema() {
    let mut idx = fixture();
    idx.header.groups[0].bounds = Some((i64::MIN, i64::MIN));
    idx.header.groups[1].bounds = Some((i64::MAX - 1, i64::MAX));
    idx.header.groups[2].bounds = Some((i64::MAX, i64::MAX));
    let plan = |field, start_us, end_us| {
        idx.plan_windowed(
            idx.binding(),
            REGEX,
            "[0-9]",
            View::Raw,
            EventTimeWindow {
                field,
                start_us,
                end_us,
            },
            PlanBudget::default(),
        )
    };
    let clock = EventTimeField::UnixMicroseconds(idx.binding().guard_field_id);
    assert_eq!(
        plan(clock, i64::MIN, i64::MIN + 1).unwrap().files[0].ranges,
        Some(vec![(i64::MIN, i64::MIN)])
    );
    assert_eq!(
        plan(clock, i64::MAX - 1, i64::MAX).unwrap().files[0].ranges,
        Some(vec![(i64::MAX - 1, i64::MAX)])
    );
    assert!(plan(clock, 0, 0).is_err());
    assert!(plan(clock, 1, 0).is_err());
    assert!(plan(EventTimeField::UnixMicroseconds(2), -1, 0).is_err());
    assert!(plan(EventTimeField::TimestampUsUtc(1), -1, 0).is_err());
}
