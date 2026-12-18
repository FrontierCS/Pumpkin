import assert from "node:assert/strict";
import { test } from "node:test";

import { shown } from "./text.js";

test("shows each character that steers a display escaped", () => {
  // A file's name that sets a terminal's title, moves to the line's start, reverses what follows,
  // and starts a style with the 8-bit CSI.
  const quoted = "a\u001b]0;title\u0007\r\u202eb\nc\td\u009b1m\u007f\u0000";
  assert.equal(shown(quoted), "a\\u{1b}]0;title\\u{7}\\r\\u{202e}b\nc\td\\u{9b}1m\\u{7f}\\0");
});

test("leaves a line that ends with CRLF as it reads", () => {
  assert.equal(shown("first\r\nsecond\r"), "first\r\nsecond\\r");
});

test("leaves the page's own words as they are", () => {
  const words = "Reading the log: 1.2 MiB of 3.4 MiB — “quoted”, 日本語, 🎃";
  assert.equal(shown(words), words);
});
