use crate::membership_reader::settings::Settings;

/// Above 1,000 the statistics end with no growth at all.
#[test]
fn a_number_of_repetitions_that_cannot_be_judged_is_refused() {
    let settings = |repetitions: &str| {
        let repetitions = repetitions.to_owned();
        Settings::from_variables(move |name| {
            (name == "BENCH_REPETITIONS").then(|| repetitions.clone())
        })
    };
    for accepted in [3, 1_000] {
        let settings = settings(&accepted.to_string()).unwrap();
        assert_eq!(settings.repetitions, accepted);
    }
    for refused in ["2", "1001"] {
        let err = settings(refused).err().expect("refused").to_string();
        assert!(err.contains("BENCH_REPETITIONS"), "{err}");
    }
}
