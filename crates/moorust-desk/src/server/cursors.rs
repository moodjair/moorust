//! The pointer's pictures, in the manner of the usual Linux themes: white with a dark
//! outline. `#` is the outline, `.` the fill, a space shows what is underneath.

use crate::canvas::Canvas;

/// A picture and the point in it that is where the pointer is.
pub struct Art {
    pub rows: &'static [&'static str],
    pub hot: (i32, i32),
}

pub const ARROW: Art = Art {
    hot: (0, 0),
    rows: &[
        "#",
        "##",
        "#.#",
        "#..#",
        "#...#",
        "#....#",
        "#.....#",
        "#......#",
        "#.......#",
        "#........#",
        "#.........#",
        "#......#####",
        "#...#..#",
        "#..##..#",
        "#.#  #..#",
        "##   #..#",
        "#     #..#",
        "      #..#",
        "       ##",
    ],
};

pub const HAND: Art = Art {
    hot: (6, 0),
    rows: &[
        "     ##",
        "    #..#",
        "    #..#",
        "    #..#",
        "    #..#",
        "    #..###",
        "    #..#..###",
        "    #..#..#..##",
        "    #..#..#..#.#",
        "### #..#..#..#..#",
        "#..##........#..#",
        "#...#...........#",
        " #..#...........#",
        "  #.............#",
        "  #.............#",
        "   #...........#",
        "    #..........#",
        "    #..........#",
        "     #........#",
        "     #........#",
        "     ##########",
    ],
};

/// The open hand, for what can be picked up.
pub const GRAB: Art = Art {
    hot: (8, 9),
    rows: &[
        "       ##",
        "   ## #..###",
        "  #..##..#..#",
        "  #..##..#..# #",
        "   #..#..#..##.#",
        "   #..#..#..#..#",
        " ## #.......#..#",
        "#..##..........#",
        "#...#.........#",
        " #............#",
        "  #...........#",
        "  #..........#",
        "   #.........#",
        "    #.......#",
        "     #......#",
        "     ########",
    ],
};

/// The closed hand, while it is held.
pub const GRABBING: Art = Art {
    hot: (8, 7),
    rows: &[
        "",
        "",
        "",
        "    ## ## ##",
        "   #..#..#..##",
        "   #........#.#",
        "    #.........#",
        "   ##.........#",
        "  #...........#",
        "  #..........#",
        "   #.........#",
        "    #.......#",
        "     #......#",
        "     ########",
    ],
};

pub const TEXT: Art = Art {
    hot: (4, 9),
    rows: &[
        "### ###",
        "#..#..#",
        "###.###",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "  #.#",
        "###.###",
        "#..#..#",
        "### ###",
    ],
};

/// Left and right; up and down is the same turned on its side.
pub const SIDEWAYS: Art = Art {
    hot: (11, 5),
    rows: &[
        "",
        "    ##           ##",
        "   #.#           #.#",
        "  #..#############..#",
        " #...................#",
        "#.....................#",
        " #...................#",
        "  #..#############..#",
        "   #.#           #.#",
        "    ##           ##",
    ],
};

/// From the top left to the bottom right; the other diagonal is its mirror image.
pub const DIAGONAL: Art = Art {
    hot: (7, 7),
    rows: &[
        "########",
        "#.....#",
        "#....#",
        "#.....#",
        "#..#...#",
        "#.# #...#",
        "##   #...# ##",
        "#     #...#.#",
        "       #.....#",
        "        #...#",
        "        #....#",
        "       #.....#",
        "      ########",
    ],
};

pub const MOVE: Art = Art {
    hot: (10, 10),
    rows: &[
        "          #",
        "         #.#",
        "        #...#",
        "       #.....#",
        "       ###.###",
        "         #.#",
        "    ##   #.#   ##",
        "   #.#   #.#   #.#",
        "  #..#####.#####..#",
        " #.................#",
        "#...................#",
        " #.................#",
        "  #..#####.#####..#",
        "   #.#   #.#   #.#",
        "    ##   #.#   ##",
        "         #.#",
        "       ###.###",
        "       #.....#",
        "        #...#",
        "         #.#",
        "          #",
    ],
};

/// How a picture is turned before it is drawn.
#[derive(Clone, Copy, PartialEq)]
pub enum Turn {
    None,
    /// Rows become columns.
    Side,
    /// Left becomes right.
    Mirror,
}

pub fn draw(c: &mut Canvas, x: i32, y: i32, art: &Art, turn: Turn) {
    let width = art.rows.iter().map(|r| r.len()).max().unwrap_or(0) as i32;
    for (row, line) in art.rows.iter().enumerate() {
        for (column, mark) in line.bytes().enumerate() {
            let colour = match mark {
                b'#' => 0x000000,
                b'.' => 0xffffff,
                _ => continue,
            };
            let (column, row) = (column as i32, row as i32);
            let (dx, dy) = match turn {
                Turn::None => (column - art.hot.0, row - art.hot.1),
                Turn::Side => (row - art.hot.1, column - art.hot.0),
                Turn::Mirror => (width - 1 - column - (width - 1 - art.hot.0), row - art.hot.1),
            };
            c.fill(x + dx, y + dy, 1, 1, colour);
        }
    }
}
