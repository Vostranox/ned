;;; revert.el --- the `golden revert' oracle: what Emacs' revert-buffer does  -*- lexical-binding: t -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; Run as `emacs -Q --batch -l scripts/revert.el' with HOME and REVERT_DIR in a scratch directory (see
;; ../PROVENANCE.toml). Each case writes OLD to a file, visits it, puts point and mark, optionally edits
;; the buffer, writes NEW to the file (or deletes it) and reverts, once with `revert-buffer' as the user's
;; `SPC a g' calls it and once with `revert-buffer-with-fine-grain'; then it undoes the revert once.
;;
;; Output: one block per case, `key TAB value' lines ending with `end'. Positions are 0-based (Emacs'
;; minus one); texts escape backslash, newline and tab as \\, \n and \t; `nil'/`t' are Lisp booleans; the
;; scratch directory reads `$DIR/' in prompts and errors.

(require 'cl-lib)
(require 'files)

;; The user's configuration at ee91d77 (lisp/adh-emacs.el:139).
(setq revert-without-query '(".*"))
(setq use-short-answers t)
(setq create-lockfiles nil
      make-backup-files nil)

(defvar oracle-dir (file-name-as-directory (or (getenv "REVERT_DIR") (make-temp-file "revert" t))))

(defun oracle-escape (text)
  "TEXT with backslash, newline and tab escaped."
  (replace-regexp-in-string
   "\t" "\\\\t"
   (replace-regexp-in-string
    "\n" "\\\\n"
    (replace-regexp-in-string "\\\\" "\\\\\\\\" text))))

(defun oracle-line (key value)
  "Print KEY and VALUE as one line."
  (princ (format "%s\t%s\n" key value)))

(defun oracle-write (file text)
  "Write TEXT to FILE, bytes as they are."
  (let ((coding-system-for-write 'no-conversion))
    (with-temp-file file (insert text))))

(defvar oracle-answer nil "The answer the case gives to a question.")
(defvar oracle-prompts nil "The questions asked, newest first.")

(defun oracle-portable (text)
  "TEXT with the scratch directory as `$DIR/'."
  (string-replace oracle-dir "$DIR/" text))

(defun oracle-ask (prompt)
  "Record PROMPT and answer with `oracle-answer'."
  (push (oracle-portable prompt) oracle-prompts)
  oracle-answer)

(defun oracle-revert (file point mark edit change fine)
  "Visit FILE, put POINT and MARK, apply EDIT, CHANGE the file, then revert (FINE: with fine grain).
Return (point mark text modified error undo-text)."
  (let ((buffer (find-file-noselect file))
        (inhibit-message t))
    (unwind-protect
        (with-current-buffer buffer
          (buffer-enable-undo)
          (goto-char (1+ point))
          (set-mark (1+ mark))
          (when edit
            (save-excursion (goto-char (1+ (car edit))) (insert (cdr edit))))
          (undo-boundary)
          (funcall change file)
          (let ((err nil))
            (condition-case e
                (cl-letf (((symbol-function 'yes-or-no-p) #'oracle-ask)
                          ((symbol-function 'y-or-n-p) #'oracle-ask))
                  (if fine (revert-buffer-with-fine-grain) (revert-buffer)))
              (error (setq err (oracle-portable (error-message-string e)))))
            (undo-boundary)
            (let ((after (list (1- (point)) (1- (mark t)) (buffer-string) (buffer-modified-p) err)))
              (let ((last-command nil))
                (condition-case nil (undo) (error nil)))
              (append after (list (buffer-string))))))
      (with-current-buffer buffer (set-buffer-modified-p nil))
      (kill-buffer buffer))))

(defun oracle-case (name old new point mark &rest options)
  "Print the case NAME: OLD on disk, NEW written there before the revert.
NEW nil deletes the file. OPTIONS: :edit (POS . TEXT), :answer ANSWER."
  (let* ((file (expand-file-name (concat name ".txt") oracle-dir))
         (edit (plist-get options :edit))
         (answer (plist-get options :answer))
         (change (lambda (f) (if new (oracle-write f new) (delete-file f))))
         results)
    (dolist (fine '(nil t))
      (oracle-write file old)
      (setq oracle-answer answer
            oracle-prompts nil)
      (push (cons (oracle-revert file point mark edit change fine) oracle-prompts) results))
    (setq results (nreverse results))
    (let* ((plain (car (car results)))
           (fine (car (cadr results)))
           (prompts (cdr (car results))))
      (oracle-line "case" name)
      (oracle-line "old" (oracle-escape old))
      (oracle-line "new" (if new (oracle-escape new) "-"))
      (oracle-line "point" point)
      (oracle-line "mark" mark)
      (when edit
        (oracle-line "edit" (format "%d\t%s" (car edit) (oracle-escape (cdr edit)))))
      (when answer (oracle-line "answer" (if (eq answer t) "yes" "no")))
      (dolist (prompt (reverse prompts)) (oracle-line "prompt" (oracle-escape prompt)))
      (oracle-line "revert_point" (nth 0 plain))
      (oracle-line "revert_mark" (nth 1 plain))
      (oracle-line "fine_point" (nth 0 fine))
      (oracle-line "fine_mark" (nth 1 fine))
      (oracle-line "text" (oracle-escape (nth 2 plain)))
      (oracle-line "modified" (nth 3 plain))
      (when (nth 4 plain) (oracle-line "error" (oracle-escape (nth 4 plain))))
      (oracle-line "undo_text" (oracle-escape (nth 5 plain)))
      (princ "end\n"))))

(princ (format "# revert-buffer oracle: GNU Emacs %s, revert-without-query %S\n" emacs-version revert-without-query))

;; An unmodified buffer reverts without a question; point and mark in the unchanged head and tail stay.
(oracle-case "head_kept" "alpha\nbeta\ngamma\n" "alpha\nBETA\ngamma\n" 2 14)
(oracle-case "tail_kept" "alpha\nbeta\ngamma\n" "alpha\nBETA\ngamma\n" 13 1)
;; A changed line keeps the characters before and after its change.
(oracle-case "same_line_head" "let x = old_value;\n" "let x = new_value;\n" 4 15)
(oracle-case "inside_change" "one two three\n" "one 2 three\n" 5 0)
;; Unchanged lines between two changes.
(oracle-case "between_changes" "a\nb\nc\nd\ne\n" "A\nb\nc\nd\nE\n" 4 6)
(oracle-case "lines_inserted_above" "x\ny\n" "inserted\nx\ny\n" 2 0)
(oracle-case "line_deleted_around_point" "keep\ndrop me\nkeep too\n" "keep\nkeep too\n" 8 15)
(oracle-case "whole_rewrite" "abc\n" "xyz\n" 2 1)
(oracle-case "no_change" "same\n" "same\n" 2 0)
(oracle-case "final_newline_added" "last" "last\n" 4 0)
;; A modified buffer asks before it drops its edits.
(oracle-case "modified_yes" "base\n" "disk\n" 0 0 :edit '(0 . "mine ") :answer t)
(oracle-case "modified_no" "base\n" "disk\n" 0 0 :edit '(0 . "mine ") :answer nil)
;; A file that is gone cannot be reverted to.
(oracle-case "deleted" "gone\n" nil 1 0)

;;; revert.el ends here
