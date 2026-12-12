use super::Table;

#[test]
fn a_control_character_in_a_cell_does_not_split_the_row() {
    let table = Table::new(["NAME", "VALUE"], &[["a\nb", "ok"]]);
    assert_eq!(table.render(), "NAME  VALUE\na\\nb  ok\n");
}

#[test]
fn a_wide_cell_pads_by_display_width_not_character_count() {
    let table = Table::new(
        ["SETTING", "VALUE"],
        &[["\u{4e2d}\u{6587}", "ok"], ["abcd", "x"]],
    );
    assert_eq!(
        table.render(),
        "SETTING  VALUE\n\u{4e2d}\u{6587}     ok\nabcd     x\n"
    );
}

#[test]
fn a_wide_cell_sets_the_column_width_by_display_width() {
    let table = Table::new(["ID", "VALUE"], &[["\u{4e2d}\u{6587}", "x"], ["ab", "y"]]);
    assert_eq!(
        table.render(),
        "ID    VALUE\n\u{4e2d}\u{6587}  x\nab    y\n"
    );
}
