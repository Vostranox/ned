;;; transpose.el --- What Emacs' transpose-chars and transpose-words do -*- lexical-binding: t -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; Every case is a buffer in fundamental mode (the standard syntax table), point and maybe a mark
;; (0-based character offsets, the mark active when the case says so), maybe a prefix argument and a
;; read-only buffer, and one press of `transpose-chars' (C-t) or `transpose-words' (M-t), run as the
;; command loop runs it: the prefix as `current-prefix-arg', the region deactivated after a change.  Its
;; record holds the input, then the text, point, mark, whether the region is active and the error.
;;
;; Run with HOME redirected into a scratch directory; no init file is read (PROVENANCE.toml):
;;   HOME=$S/home emacs -Q --batch -l transpose.el > transpose.json

(require 'json)

(transient-mark-mode 1)

(defconst ned-transpose--cases
  '((:name "chars-middle" :command transpose-chars :text "abcd" :point 2)
    (:name "chars-after-first" :command transpose-chars :text "abcd" :point 1)
    (:name "chars-line-end" :command transpose-chars :text "ab\ncd" :point 2)
    (:name "chars-buffer-end" :command transpose-chars :text "abc" :point 3)
    (:name "chars-buffer-start" :command transpose-chars :text "abc" :point 0)
    (:name "chars-empty-first-line" :command transpose-chars :text "\nab" :point 0)
    (:name "chars-one-char-line-end" :command transpose-chars :text "a\nb" :point 1)
    (:name "chars-line-start" :command transpose-chars :text "ab\ncd" :point 3)
    (:name "chars-empty-line" :command transpose-chars :text "ab\n\ncd" :point 3)
    (:name "chars-tab" :command transpose-chars :text "a\tb" :point 2)
    (:name "chars-accented" :command transpose-chars :text "éa" :point 1)
    (:name "chars-accented-end" :command transpose-chars :text "café" :point 4)
    (:name "chars-cjk" :command transpose-chars :text "日本語" :point 1)
    (:name "chars-emoji" :command transpose-chars :text "a😀b" :point 2)
    (:name "chars-emoji-line-end" :command transpose-chars :text "x😀\ny" :point 2)
    (:name "chars-combining" :command transpose-chars :text "éx" :point 2)
    (:name "chars-prefix-1" :command transpose-chars :text "abcd" :point 2 :prefix 1)
    (:name "chars-prefix-2" :command transpose-chars :text "abcde" :point 1 :prefix 2)
    (:name "chars-prefix-2-line-end" :command transpose-chars :text "abc\nde" :point 3 :prefix 2)
    (:name "chars-prefix-minus-1" :command transpose-chars :text "abcde" :point 3 :prefix -1)
    (:name "chars-prefix-minus-2" :command transpose-chars :text "abcde" :point 4 :prefix -2)
    (:name "chars-prefix-past-end" :command transpose-chars :text "abc" :point 1 :prefix 5)
    (:name "chars-prefix-past-start" :command transpose-chars :text "abc" :point 2 :prefix -3)
    (:name "chars-prefix-0" :command transpose-chars :text "abcdef" :point 1 :mark 4 :prefix 0)
    (:name "chars-prefix-0-mark-before" :command transpose-chars :text "abcdef" :point 4 :mark 1 :prefix 0)
    (:name "chars-prefix-0-adjacent" :command transpose-chars :text "abcd" :point 1 :mark 2 :prefix 0)
    (:name "chars-prefix-0-line-end" :command transpose-chars :text "abc" :point 3 :mark 0 :prefix 0)
    (:name "chars-prefix-0-no-mark" :command transpose-chars :text "abc" :point 1 :prefix 0)
    (:name "chars-prefix-0-same" :command transpose-chars :text "abc" :point 1 :mark 1 :prefix 0)
    (:name "chars-mark-before" :command transpose-chars :text "abcd" :point 2 :mark 0 :active t)
    (:name "chars-mark-in-first" :command transpose-chars :text "abcd" :point 2 :mark 1)
    (:name "chars-mark-at-point" :command transpose-chars :text "abcd" :point 2 :mark 2)
    (:name "chars-mark-in-second" :command transpose-chars :text "abcd" :point 2 :mark 3)
    (:name "chars-read-only" :command transpose-chars :text "abc" :point 1 :read-only t)
    (:name "words-inside-first" :command transpose-words :text "foo bar" :point 1)
    (:name "words-end-of-first" :command transpose-words :text "foo bar" :point 3)
    (:name "words-start-of-second" :command transpose-words :text "foo bar" :point 4)
    (:name "words-buffer-start" :command transpose-words :text "foo bar" :point 0)
    (:name "words-buffer-end" :command transpose-words :text "foo bar" :point 7)
    (:name "words-punctuation" :command transpose-words :text "foo, bar" :point 3)
    (:name "words-three" :command transpose-words :text "one two three" :point 5)
    (:name "words-lines" :command transpose-words :text "foo\nbar" :point 3)
    (:name "words-spaces" :command transpose-words :text "foo   bar" :point 4)
    (:name "words-underscore" :command transpose-words :text "foo_bar baz" :point 7)
    (:name "words-hyphen" :command transpose-words :text "foo-bar baz" :point 3)
    (:name "words-apostrophe" :command transpose-words :text "don't stop" :point 0)
    (:name "words-digits" :command transpose-words :text "foo 42 bar" :point 6)
    (:name "words-accented" :command transpose-words :text "café naïve" :point 4)
    (:name "words-cjk" :command transpose-words :text "漢字 かな" :point 2)
    (:name "words-scripts" :command transpose-words :text "abc日本" :point 3)
    (:name "words-one" :command transpose-words :text "foo" :point 1)
    (:name "words-none" :command transpose-words :text "  ,  " :point 2)
    (:name "words-end-punctuation" :command transpose-words :text "foo bar." :point 8)
    (:name "words-prefix-2" :command transpose-words :text "a b c d" :point 1 :prefix 2)
    (:name "words-prefix-minus-1" :command transpose-words :text "one two three" :point 13 :prefix -1)
    (:name "words-prefix-minus-2" :command transpose-words :text "a b c d" :point 7 :prefix -2)
    (:name "words-prefix-past-end" :command transpose-words :text "a b" :point 1 :prefix 3)
    (:name "words-prefix-past-start" :command transpose-words :text "a b" :point 3 :prefix -3)
    (:name "words-prefix-0" :command transpose-words :text "one two three four" :point 1 :mark 9
           :prefix 0)
    (:name "words-prefix-0-spaces" :command transpose-words :text "one  two three" :point 4 :mark 10
           :prefix 0)
    (:name "words-prefix-0-mark-before" :command transpose-words :text "one two three" :point 9 :mark 1
           :prefix 0)
    (:name "words-prefix-0-active" :command transpose-words :text "one two three four" :point 1 :mark 9
           :prefix 0 :active t)
    (:name "words-prefix-0-no-mark" :command transpose-words :text "foo bar" :point 1 :prefix 0)
    (:name "words-prefix-0-same-word" :command transpose-words :text "foo bar" :point 1 :mark 2 :prefix 0)
    (:name "words-mark-before" :command transpose-words :text "x a bbb c" :point 3 :mark 0 :active t)
    (:name "words-mark-in-first" :command transpose-words :text "a bbb c" :point 1 :mark 0)
    (:name "words-mark-at-first-end" :command transpose-words :text "a bbb c" :point 0 :mark 1)
    (:name "words-mark-between" :command transpose-words :text "a bbb c" :point 1 :mark 2)
    (:name "words-mark-in-second" :command transpose-words :text "a bbb c" :point 1 :mark 3)
    (:name "words-mark-after" :command transpose-words :text "a bbb c" :point 1 :mark 6)
    (:name "words-read-only" :command transpose-words :text "foo bar" :point 1 :read-only t))
  "The cases: a command, a text, point, maybe a mark (active with `:active'), a prefix argument and a
read-only buffer.")

(defun ned-transpose--offset (pos)
  "POS as a 0-based character offset, or nil."
  (and pos (1- pos)))

(defun ned-transpose--press (command prefix)
  "Runs COMMAND as one press of the command loop with PREFIX; returns the error message or nil."
  (setq this-command command)
  (let ((current-prefix-arg prefix)
        (deactivate-mark nil)
        err)
    (condition-case e
        (call-interactively command)
      (error (setq err (error-message-string e))))
    ;; The command loop deactivates the region after a command that changed the buffer.
    (when (and deactivate-mark (not err))
      (deactivate-mark))
    err))

(defun ned-transpose--run (case)
  "The record of CASE."
  (with-temp-buffer
    (insert (plist-get case :text))
    (goto-char (1+ (plist-get case :point)))
    (let ((mark (plist-get case :mark)))
      (when mark
        (push-mark (1+ mark) t (plist-get case :active))))
    (setq buffer-read-only (plist-get case :read-only))
    (let ((err (ned-transpose--press (plist-get case :command) (plist-get case :prefix))))
      `((name . ,(plist-get case :name))
        (command . ,(symbol-name (plist-get case :command)))
        (input . ((text . ,(plist-get case :text))
                  (point . ,(plist-get case :point))
                  (mark . ,(plist-get case :mark))
                  (active . ,(if (plist-get case :active) t :json-false))
                  (prefix . ,(plist-get case :prefix))
                  (read_only . ,(if (plist-get case :read-only) t :json-false))))
        (text . ,(buffer-substring-no-properties (point-min) (point-max)))
        (point . ,(ned-transpose--offset (point)))
        (mark . ,(ned-transpose--offset (mark t)))
        (active . ,(if (region-active-p) t :json-false))
        (error . ,err)))))

(princ "[\n")
(princ (mapconcat (lambda (case) (json-encode (ned-transpose--run case))) ned-transpose--cases ",\n"))
(princ "\n]\n")

;;; transpose.el ends here
