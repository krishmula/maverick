//! The pixel body the user picks a measurement on.

use maverick_core::fitness::Part;

/// The left half of the body, a letter for each cell. The last column is the middle of the body,
/// and the right half mirrors the rest. `#` is a cell that is not measured.
const HALF: [&str; 39] = [
    ".........##",
    "........###",
    "........###",
    "........###",
    "........###",
    ".........##",
    ".........nn",
    ".........nn",
    "......sssss",
    "....sssssss",
    "...ssssssss",
    "..aaa.ccccc",
    "..aaa.ccccc",
    "..aaa.ccccc",
    "..aaa.ccccc",
    "..aaa.ccccc",
    "..##...cccc",
    "..##...wwww",
    "..##...wwww",
    ".###...wwww",
    ".##....wwww",
    ".##...hhhhh",
    ".##...hhhhh",
    ".##..hhhhhh",
    ".##..hhhhhh",
    ".....ttttt.",
    ".....ttttt.",
    ".....ttttt.",
    ".....tttt..",
    "......ttt..",
    "......ttt..",
    "......###..",
    "......vvv..",
    ".....vvvv..",
    ".....vvvv..",
    "......vvv..",
    "......##...",
    "......##...",
    ".....###...",
];

const HALF_COLUMNS: usize = 11;
pub const COLUMNS: usize = HALF_COLUMNS * 2 - 1;
pub const ROWS: usize = HALF.len();

fn part(letter: u8) -> Option<Part> {
    match letter {
        b'n' => Some(Part::Neck),
        b's' => Some(Part::Shoulders),
        b'c' => Some(Part::Chest),
        b'a' => Some(Part::Arm),
        b'w' => Some(Part::Waist),
        b'h' => Some(Part::Hips),
        b't' => Some(Part::Thigh),
        b'v' => Some(Part::Calf),
        _ => None,
    }
}

/// Every cell of the body: its column, its row and the part it belongs to.
pub fn cells() -> impl Iterator<Item = (usize, usize, Option<Part>)> {
    HALF.iter().enumerate().flat_map(|(row, half)| {
        (0..COLUMNS).filter_map(move |column| {
            let letter = half.as_bytes()[column.min(COLUMNS - 1 - column)];
            (letter != b'.').then(|| (column, row, part(letter)))
        })
    })
}

/// The runs of cells of one part, as the column and row they start at and their length.
pub fn runs(wanted: Part) -> Vec<(usize, usize, usize)> {
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for (column, row, _) in cells().filter(|(_, _, part)| *part == Some(wanted)) {
        match runs.last_mut() {
            Some((start, on, length)) if *on == row && *start + *length == column => *length += 1,
            _ => runs.push((column, row, 1)),
        }
    }
    runs
}

/// Where the line from a part's label meets the body: the outer edge of the part, halfway down it.
pub fn anchor(wanted: Part, from_right: bool) -> (f32, f32) {
    let runs = runs(wanted);
    let rows = runs.iter().map(|(_, row, _)| *row);
    let (top, bottom) = (rows.clone().min().unwrap_or(0), rows.max().unwrap_or(0));
    let middle = (top + bottom) / 2;
    let on_row = runs.iter().filter(|(_, row, _)| *row == middle);
    let edge = if from_right {
        on_row.map(|(start, _, length)| start + length).max()
    } else {
        on_row.map(|(start, _, _)| *start).min()
    };
    (edge.unwrap_or(0) as f32, middle as f32 + 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_can_be_picked_on_the_body() {
        assert!(HALF.iter().all(|row| row.len() == HALF_COLUMNS));
        for part in Part::ALL {
            assert!(!runs(part).is_empty(), "{part:?}");
            let (left, right) = (anchor(part, false).0, anchor(part, true).0);
            assert_eq!(left + right, COLUMNS as f32, "{part:?} is the same on both sides");
        }
    }
}
