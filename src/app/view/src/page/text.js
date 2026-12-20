// How the page shows text that may quote a record. It touches no document, so Node's test runner
// imports it as the browser does.

// Each control character but a newline, a tab, or a carriage return before a newline, and each
// bidi control, which would reorder the interface around it. rustc replaces both in the source
// that it quotes:
// https://github.com/rust-lang/rust/blob/58cf8f9c35b355199727627d07ae34a4e2846d67/compiler/rustc_errors/src/emitter.rs#L434-L480
const STEERING = /\r(?!\n)|[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/gu;

// `text` with each character that `STEERING` matches escaped in the form of Rust's
// `char::escape_debug`. The page's own words hold none of them.
/** @param {string} text */
export const shown = (text) => text.replace(STEERING, (c) => (c === "\0" ? "\\0" : c === "\r" ? "\\r" : "\\u{" + c.charCodeAt(0).toString(16) + "}"));
