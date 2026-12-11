use super::GoingSeatPrice;

#[test]
fn going_price_is_the_lower_median_not_the_mean_or_the_upper_median() {
    // Mean 28,250; upper median 10,000; lower median 2,000.
    let price = GoingSeatPrice::from_prices(vec![100_000, 1_000, 10_000, 2_000], 50)
        .expect("four prices make a going price");
    assert_eq!(
        price,
        GoingSeatPrice {
            price_msats: 2_000,
            guardians: 4,
            checked_at: 50,
        }
    );
    // An odd count takes the middle, whatever order the prices came in.
    assert_eq!(
        GoingSeatPrice::from_prices(vec![9, 1, 5], 0).map(|price| price.price_msats),
        Some(5)
    );
}

#[test]
fn fewer_than_three_guardians_make_no_going_price() {
    assert_eq!(GoingSeatPrice::from_prices(vec![], 0), None);
    assert_eq!(GoingSeatPrice::from_prices(vec![7, 8], 0), None);
    assert!(GoingSeatPrice::from_prices(vec![7, 8, 9], 0).is_some());
}

#[test]
fn a_going_price_stands_for_two_hours_after_its_read() {
    let price = GoingSeatPrice::from_prices(vec![1, 2, 3], 1_000).expect("three prices");
    assert_eq!(price.current(1_000 + 7_200), Some(price));
    assert_eq!(price.current(1_000 + 7_201), None);
}
