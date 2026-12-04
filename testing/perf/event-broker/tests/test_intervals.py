from runner.intervals import count, difference, normalize, union


def test_normalize_sorts_and_merges_adjacent_and_overlapping_ranges():
    assert normalize([[20, 25], [1, 3], [4, 6], [10, 12], [11, 15], [24, 30], [8, 8]]) == [
        [1, 6],
        [8, 8],
        [10, 15],
        [20, 30],
    ]
    assert normalize([[5, 9], [1, 20]]) == [[1, 20]]
    assert normalize([]) == []


def test_union_of_disjoint_and_overlapping_sets():
    assert union([[1, 3], [10, 12]], [[5, 6]]) == [[1, 3], [5, 6], [10, 12]]
    assert union([[1, 3], [10, 12]], [[4, 4], [11, 20]]) == [[1, 4], [10, 20]]
    assert union([], [[7, 9]]) == [[7, 9]]
    assert union([[7, 9]], []) == [[7, 9]]


def test_difference_cuts_holes_and_edges():
    assert difference([[1, 10]], [[3, 4], [10, 10]]) == [[1, 2], [5, 9]]
    assert difference([[1, 10]], [[1, 1]]) == [[2, 10]]
    assert difference([[1, 10], [20, 30]], [[5, 25]]) == [[1, 4], [26, 30]]
    assert difference([[1, 10], [20, 30]], [[0, 40]]) == []
    assert difference([[5, 6]], [[1, 2], [8, 9]]) == [[5, 6]]
    assert difference([[1, 3], [5, 7]], [[2, 2], [6, 6]]) == [[1, 1], [3, 3], [5, 5], [7, 7]]
    assert difference([], [[1, 2]]) == []
    assert difference([[1, 2]], []) == [[1, 2]]


def test_count_of_ranges():
    assert count([[1, 1], [3, 7], [10, 1_000_009]]) == 1_000_006
    assert count([]) == 0
