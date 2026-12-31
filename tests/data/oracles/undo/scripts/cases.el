;;; cases.el --- the undo replays of tests/data/oracles/undo  -*- lexical-binding: t; -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; The configured keys in meow's normal state: `b' undo, `B' undo-redo, `n' set-mark-command,
;; `c'/`d' forward/backward-word, `h'/`i' backward/forward-char, `z' kill-word, `t' insert state and
;; `<escape>' back to normal, `C-/' universal-argument.  `<f5>' and `<f6>' are replay.el's commands that
;; edit several places at once, `<f8>' replaces four characters, `C-/ N <f7>' moves to position N.

;;; Undo chains

(replay-case "chain" "" 0
             "t a <escape> t b <escape> t c <escape> b b b b")
(replay-case "break-undoes-the-undos" "" 0
             "t a <escape> t b <escape> t c <escape> b b h b b b b")
(replay-case "redo" "" 0
             "t a <escape> t b <escape> t c <escape> b b B B B")
(replay-case "redo-after-a-break" "" 0
             "t a <escape> t b <escape> b h B")
(replay-case "redo-with-a-count" "" 0
             "t a <escape> t b <escape> t c <escape> b b b C-/ 2 B b")
(replay-case "nothing-to-redo" "" 0
             "t a <escape> B")
(replay-case "count" "" 0
             "t a <escape> t b <escape> t c <escape> C-/ 2 b b b")
(replay-case "amalgamation" "" 0
             "t a b c d e f g h i j k l m n o p q r s t u v w x y <escape> b b b")
(replay-case "amalgamated-deletions" "alpha beta gamma\n" 10
             "t DEL DEL DEL <escape> b")

(replay-case "redo-count-beyond-the-undos" "" 0
             "t a <escape> t b <escape> b C-/ 3 B")
(replay-case "redo-after-undoing-the-undos" "" 0
             "t a <escape> t b <escape> b b n n b b"
             "B B")

;;; Undo in region

(replay-case "region-n-c-c-b-b" "one two three four five\n" 4
             "t X <escape> c c c t Y <escape> d d d d i i t Z <escape> d n c c b b b")
(replay-case "region-forced-by-a-raw-prefix" "one two three four five\n" 4
             "t X <escape> c c c t Y <escape> d d d d n n c c C-/ b b"
             "b")
(replay-case "region-with-a-count" "one two three four five\n" 4
             "t X <escape> c t Z <escape> c c t Y <escape> d d d d n c c c C-/ 3 b b"
             "b")
(replay-case "redo-after-a-region-undo" "one two three four five\n" 4
             "t X <escape> c c c t Y <escape> d d d d n c c b B B"
             "b" "B")
(replay-case "redo-inside-a-region-chain" "one two three four five\n" 4
             "t X <escape> c t Z <escape> c c t Y <escape> d d d d n c c c b b B b"
             "b b")
(replay-case "plain-undo-after-a-region-undo" "one two three four five\n" 4
             "t X <escape> c c c t Y <escape> d d d d n c c b h b b b")
(replay-case "region-rebased-through-later-changes" "alpha beta gamma delta\n" 11
             "t X <escape> d d t Y Y <escape> c c n d b b")
(replay-case "region-restores-a-deletion" "alpha beta gamma delta\n" 6
             "z c t Q <escape> d d d n c c c b b b")
(replay-case "region-takes-part-of-a-command" "see the green tree here\n" 0
             "<f5> c c c n c c b b")
(replay-case "region-restores-part-of-a-deletion" "axbx cxdx exfx\n" 0
             "<f6> c n c b b")
(replay-case "region-undoes-an-undo" "alpha beta gamma\n" 6
             "t X <escape> b h d n c c b b b")
(replay-case "empty-region" "" 0
             "t a <escape> t b <escape> n b b b")
(replay-case "nothing-inside-the-region" "alpha beta gamma\n" 5
             "t X Y <escape> d n i i i i b")
(replay-case "raw-prefix-with-an-empty-region" "" 0
             "t a <escape> t b <escape> n n C-/ b b b")
(replay-case "region-starts-at-a-deletion" "alpha beta gamma delta\n" 11
             "t X <escape> d d z n c b b b")
(replay-case "amalgamated-typing-partly-inside" "" 0
             "t a b c <escape> h h n i b")
(replay-case "region-redo-with-a-count" "one two three four five\n" 4
             "t X <escape> c t Z <escape> c c t Y <escape> d d d d n c c c b b C-/ 2 B"
             "b")

;;; Chained undos after `B' and after errors

(replay-case "redo-after-a-region-undo-then-a-plain-undo" "one two three four five\n" 4
             "t X <escape> h n c c b B b b")
(replay-case "redo-after-a-region-undo-continues-the-plain-chain" "one two three four five\n" 4
             "t X <escape> c c t Y <escape> b C-/ 4 <f7> n C-/ 6 <f7> b B b")
(replay-case "redo-of-two-after-a-region-undo" "one two three four five\n" 4
             "t X <escape> c c t Y <escape> h n C-/ 0 <f7> b C-/ 2 B b")
(replay-case "a-failed-redo-breaks-the-chain" "abc" 0
             "t X <escape> i i n n i C-/ b"
             "+B"
             "+b")

;;; Where text a deletion removed comes back

(replay-case "region-restores-a-deletion-after-a-later-insertion" "aedbcgffga" 7
             "t DEL <escape> C-/ 5 <f7> n C-/ 9 <f7> b C-/ 1 <f7> t DEL <escape> C-/ 4 <f7> n C-/ 5 <f7> b")
(replay-case "region-restores-deletions-at-its-end" "alpha beta gamma\n" 6
             "t DEL <escape> z C-/ 0 <f7> n C-/ 5 <f7> b b")
(replay-case "region-restores-a-deletion-after-a-later-replacement" "alpha beta gamma\n" 6
             "t DEL <escape> <f8> C-/ 0 <f7> n C-/ 5 <f7> b"
             "C-/ 0 <f7> n C-/ 12 <f7> b")

;;; cases.el ends here
