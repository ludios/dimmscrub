//! Pictures made of squares, as sixels: the escape sequence with which some terminals draw pixels.

/// How many rows of pixels one character of a sixel sequence stands for: it is one pixel wide.
pub const BAND: usize = 6;

/// The escape sequence that draws the squares `cells`, with the top left corner of the first at
/// the terminal's cursor. The squares are `side` pixels wide and high, and in rows of `columns`;
/// the last row may have fewer, and most terminals keep what they had in the rest of it. Each of
/// `cells` is the index in `palette` of the square's color: its red, green and blue, from 0 to 255.
pub fn encode(cells: &[u8], columns: usize, side: usize, palette: &[[u8; 3]]) -> String {
    assert!(columns > 0 && side > 0, "a picture has pixels");
    let rows: Vec<&[u8]> = cells.chunks(columns).collect();
    let height = rows.len() * side;
    // The 1 after "0;" leaves the pixels that aren't drawn as they are; "1;1; says that pixels are
    // as wide as high, and is followed by the picture's size.
    let mut text = format!("\x1bP0;1q\"1;1;{};{height}", columns * side);
    // Color 0 is black, and no square has it, because konsole fills the pixels that aren't drawn
    // with it. Without a definition of it, tmux sends an invalid one, which breaks color 1.
    for (number, color) in std::iter::once(&[0; 3]).chain(palette).enumerate() {
        // Sixels take percentages.
        let [red, green, blue] = color.map(|value| (u32::from(value) * 100 + 127) / 255);
        text += &format!("#{number};2;{red};{green};{blue}");
    }
    // For each color, and each column of squares, which of the band's rows of pixels have it there:
    // the topmost is bit 0.
    let mut masks = vec![0u8; palette.len() * columns];
    for top in (0..height).step_by(BAND) {
        masks.fill(0);
        for y in top..height.min(top + BAND) {
            for (column, &color) in rows[y / side].iter().enumerate() {
                masks[usize::from(color) * columns + column] |= 1 << (y - top);
            }
        }
        if top > 0 {
            // To the start of the next band.
            text.push('-');
        }
        for (number, masks) in (1..).zip(masks.chunks(columns)) {
            // What is right of the color's last pixel needn't be sent.
            let Some(last) = masks.iter().rposition(|&mask| mask != 0) else {
                continue;
            };
            text += &format!("#{number}");
            for run in masks[..=last].chunk_by(|left, right| left == right) {
                let pixels = run.len() * side;
                let sixel = char::from(b'?' + run[0]);
                if pixels > 3 {
                    text += &format!("!{pixels}{sixel}");
                } else {
                    text.extend(std::iter::repeat_n(sixel, pixels));
                }
            }
            // Back to the start of the band, for the next color.
            text.push('$');
        }
    }
    text += "\x1b\\";
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The picture that `text` draws, as the terminal has it: a row of pixels to a string, each
    /// pixel the digit of its color's index, or "." where nothing is drawn.
    fn drawn(text: &str) -> Vec<String> {
        let body = text.strip_prefix("\x1bP0;1q\"1;1;").and_then(|rest| rest.strip_suffix("\x1b\\")).expect("a sixel sequence");
        let mut characters = body.chars().peekable();
        // The numbers between semicolons that come next.
        let numbers = |characters: &mut std::iter::Peekable<std::str::Chars>| -> Vec<usize> {
            let mut digits = String::new();
            while let Some(character) = characters.next_if(|character| character.is_ascii_digit() || *character == ';') {
                digits.push(character);
            }
            digits.split(';').map(|number| number.parse().unwrap()).collect()
        };
        let size = numbers(&mut characters);
        let mut pixels = vec![vec!['.'; size[0]]; size[1]];
        let mut x = 0;
        let mut top = 0;
        let mut color = '.';
        let mut count = 1;
        while let Some(character) = characters.next() {
            match character {
                '#' => {
                    let number = numbers(&mut characters)[0];
                    // Color 0 is only defined.
                    color = if number == 0 { '.' } else { char::from_digit(number as u32 - 1, 10).unwrap() };
                }
                '!' => count = numbers(&mut characters)[0],
                '$' => x = 0,
                '-' => {
                    x = 0;
                    top += BAND;
                }
                '?'..='~' => {
                    let mask = character as u8 - b'?';
                    for column in x..x + count {
                        for bit in (0..BAND).filter(|bit| mask & 1 << bit != 0) {
                            assert_eq!(pixels[top + bit][column], '.', "a pixel is drawn once");
                            pixels[top + bit][column] = color;
                        }
                    }
                    x += count;
                    count = 1;
                }
                _ => panic!("{character:?} in {text:?}"),
            }
        }
        pixels.into_iter().map(|row| row.into_iter().collect()).collect()
    }

    #[test]
    fn a_picture_is_encoded_a_band_and_a_color_at_a_time() {
        let palette = [[0, 0, 0], [255, 128, 3]];
        assert_eq!(encode(&[0, 1, 1, 0], 2, 1, &palette), "\x1bP0;1q\"1;1;2;2#0;2;0;0;0#1;2;0;0;0#2;2;100;50;1#1@A$#2A@$\x1b\\");
        // 8 pixels alike are a run, and squares of 8 pixels take two bands.
        assert_eq!(encode(&[1], 1, 8, &palette), "\x1bP0;1q\"1;1;8;8#0;2;0;0;0#1;2;0;0;0#2;2;100;50;1#2!8~$-#2!8B$\x1b\\");
    }

    #[test]
    fn every_square_is_drawn_at_every_size() {
        let palette = [[0; 3]; 3];
        // The last row lacks two squares.
        let cells = [0, 1, 1, 2, 2, 0, 1, 0, 0, 1, 2, 2, 1];
        for side in 1..=16 {
            let rows = drawn(&encode(&cells, 5, side, &palette));
            assert_eq!(rows.len(), 3 * side);
            for (y, row) in rows.iter().enumerate() {
                let expected: String = (0..5 * side).map(|x| cells.get(y / side * 5 + x / side).map_or('.', |&cell| char::from(b'0' + cell))).collect();
                assert_eq!(*row, expected, "row {y} of pixels with squares of {side}");
            }
        }
    }
}
