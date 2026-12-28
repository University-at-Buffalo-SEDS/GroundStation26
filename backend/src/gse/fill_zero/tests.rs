//! The zero warning's question by itself.
use super::*;

fn reading(average_kg: f32, spread_kg: f32) -> Reading {
    Reading {
        average_kg,
        spread_kg,
    }
}

#[test]
fn a_steady_reading_near_zero_asks_nothing() {
    assert_eq!(assess(reading(0.0, 0.0), false), None);
    assert_eq!(assess(reading(0.2, 0.5), false), None);
    assert_eq!(assess(reading(-0.2, 0.1), true), None);
}

#[test]
fn an_offset_or_a_moving_reading_asks_with_the_numbers() {
    let q = assess(reading(-0.42, 0.05), false).unwrap();
    assert_eq!(q.id, CONFIRM_ID);
    assert_eq!(q.title, "Zero not confirmed");
    assert_eq!(q.button, "Continue with this zero");
    assert!(q.message.contains("reads -0.4 kg"), "{}", q.message);
    assert!(
        q.message.contains("0.4 kg MORE nitrous than shown"),
        "{}",
        q.message
    );
    assert!(
        q.message.contains("8.9 kg fill mass limit"),
        "{}",
        q.message
    );
    let q = assess(reading(0.3, 0.0), false).unwrap();
    assert!(q.message.contains("0.3 kg LESS"), "{}", q.message);
    let q = assess(reading(0.05, 0.8), false).unwrap();
    assert!(
        q.message.contains("not steady: it moved by 0.8 kg"),
        "{}",
        q.message
    );
    assert!(!q.message.contains("MORE") && !q.message.contains("LESS"));
    // A tank that may hold nitrous is not called empty, and no amount is named.
    let q = assess(reading(1.5, 0.0), true).unwrap();
    assert!(
        q.message.contains("the tank may not be empty"),
        "{}",
        q.message
    );
    assert!(!q.message.contains("MORE") && !q.message.contains("LESS"));
    // Not a number is never taken as zero.
    assert!(assess(reading(f32::NAN, 0.0), false).is_some());
}

#[test]
fn the_question_moves_only_in_tenths() {
    assert_eq!(
        assess(reading(0.41, 0.0), false),
        assess(reading(0.44, 0.01), false)
    );
}
