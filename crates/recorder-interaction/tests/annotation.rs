use recorder_interaction::annotation::Annotation;

const COORDINATES: &str = "annotation coordinates must be between 0 and 1000";
const STROKE: &str = "a stroke must have 2 to 128 points";
const ARROW: &str = "an arrow must have distinct endpoints";
const TEXT: &str = "annotation text must be 1 to 120 characters of visible single-line text without controls";

#[test]
fn stroke_length_is_inclusive() {
    for count in [2, 128] {
        assert_eq!(Annotation::Stroke { points: vec![[1000, 0]; count] }.validate(), Ok(()));
    }
    for count in [0, 1, 129] {
        assert_eq!(Annotation::Stroke { points: vec![[0, 0]; count] }.validate(), Err(STROKE));
    }
}

#[test]
fn every_point_is_relative_to_the_captured_frame() {
    assert_eq!(Annotation::Arrow { from: [0, 0], to: [1000, 1000] }.validate(), Ok(()));
    for point in [[-1, 0], [1001, 0], [0, -1], [0, 1001]] {
        for annotation in [
            Annotation::Stroke { points: vec![[0, 0], point] },
            Annotation::Arrow { from: point, to: [1000, 1000] },
            Annotation::Arrow { from: [0, 0], to: point },
            Annotation::Text { at: point, text: "caption".into() },
        ] {
            assert_eq!(annotation.validate(), Err(COORDINATES), "{annotation:?}");
        }
    }
}

#[test]
fn an_arrow_must_have_a_direction() {
    assert_eq!(Annotation::Arrow { from: [500, 500], to: [500, 500] }.validate(), Err(ARROW));
}

#[test]
fn text_counts_unicode_characters_and_requires_visible_single_line_content() {
    let validate = |text: &str| Annotation::Text { at: [0, 1000], text: text.into() }.validate();
    for text in ["é", "  Señal →", &"📌".repeat(120)] {
        assert_eq!(validate(text), Ok(()), "{text:?}");
    }
    for text in [
        "", " \u{00a0}", "\u{200b}\u{feff}", "a\0b", "a\tb", "a\rb", "a\nb", "a\u{7f}b",
        "a\u{2028}b", "a\u{2029}b", &"📌".repeat(121),
    ] {
        assert_eq!(validate(text), Err(TEXT), "{text:?}");
    }
}
