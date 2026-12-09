# Claude sidebar

`DESIGN.md` in this folder describes how the sidebar works, case by case: what
a click, a closed tab, Stop, a restart or a dropped connection does for every
kind of session, and which test covers it.

* Read `DESIGN.md` before changing this crate or `crates/claude_sessions`.
* A change that alters what the sidebar does is finished only when
  `DESIGN.md` says the same in the same change: update the rows of the
  behavior tables, the known gaps and the test names it touches.
* When the code and `DESIGN.md` disagree, find out which one is wrong, fix it,
  and tell the user which.
