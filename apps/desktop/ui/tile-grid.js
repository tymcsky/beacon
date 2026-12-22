// Where the call's tiles go in the grid, and how large its cells are.
//
// Each tile covers a block of cells (its span: w columns by h rows). Tiles
// are packed in order, each into the first free spot it fits, which is how
// CSS grid places items with `grid-auto-flow: dense`, so the rows counted
// here are the rows the browser draws. Pure: no DOM, so it can be tested in
// Node (apps/desktop/tests/ui/tile-grid.test.js).

const TileGrid = (() => {
  // Cells keep the shape of a camera picture.
  const ASPECT = 16 / 9;
  // Below this a cell is too small to make anyone out: scroll instead.
  const MIN_CELL_HEIGHT = 90;
  // More columns than this never helps on a real screen.
  const MAX_COLS = 12;

  function fits(used, row, col, span) {
    for (let r = row; r < row + span.h; r++) {
      for (let c = col; c < col + span.w; c++) if (used[r]?.[c]) return false;
    }
    return true;
  }

  function take(used, row, col, span) {
    for (let r = row; r < row + span.h; r++) {
      used[r] ??= [];
      for (let c = col; c < col + span.w; c++) used[r][c] = true;
    }
  }

  // A span no wider than the grid.
  function clampSpan(span, cols) {
    return { w: Math.max(1, Math.min(span.w, cols)), h: Math.max(1, span.h) };
  }

  // How many rows the tiles fill when packed into `cols` columns.
  function rowsFor(spans, cols) {
    const used = [];
    let rows = 0;
    for (const raw of spans) {
      const span = clampSpan(raw, cols);
      for (let row = 0; ; row++) {
        const col = [...Array(cols - span.w + 1).keys()].find((c) => fits(used, row, c, span));
        if (col === undefined) continue;
        take(used, row, col, span);
        rows = Math.max(rows, row + span.h);
        break;
      }
    }
    return rows;
  }

  // The column count that shows the tiles largest in a box of width x
  // height, and the cell size that goes with it. Cells are 16:9; when even
  // the best fit is too small, cells keep a usable size and the box scrolls.
  function fit({ width, height, gap, spans }) {
    const widest = Math.max(1, ...spans.map((s) => s.w));
    const most = Math.min(MAX_COLS, Math.max(widest, spans.reduce((n, s) => n + s.w, 0)));
    let best = null;
    // From the widest tile up: on a narrow screen, fewer columns would
    // squeeze it to the size of the others.
    for (let cols = Math.min(widest, MAX_COLS); cols <= most; cols++) {
      const cellWidth = (width - (cols - 1) * gap) / cols;
      if (cellWidth <= 0) break;
      const rows = Math.max(1, rowsFor(spans, cols));
      const byHeight = (height - (rows - 1) * gap) / rows;
      const cellHeight = Math.min(cellWidth / ASPECT, byHeight);
      if (!best || cellHeight > best.cellHeight) best = { cols, rows, cellWidth: cellHeight * ASPECT, cellHeight };
    }
    if (best && best.cellHeight >= MIN_CELL_HEIGHT) return best;
    // Too small: as many usable cells across as fit, and scroll down.
    const across = Math.floor((width + gap) / (MIN_CELL_HEIGHT * ASPECT + gap));
    const cols = Math.max(1, Math.min(most, across));
    const cellWidth = Math.max(0, Math.min((width - (cols - 1) * gap) / cols, MIN_CELL_HEIGHT * ASPECT));
    return { cols, rows: rowsFor(spans, cols), cellWidth, cellHeight: cellWidth / ASPECT };
  }

  return { fit, rowsFor, clampSpan };
})();

if (typeof module !== "undefined") module.exports = TileGrid;
