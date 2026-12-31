;;; replay.el --- replay keys through the command loop and log every command  -*- lexical-binding: t; -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; Each case starts a fresh fundamental-mode buffer in meow's normal state that holds an initial text
;; and an empty undo list, then runs its key groups through `execute-kbd-macro', which goes through
;; the real command loop (undo boundaries, amalgamation, `last-command').  An error ends its group;
;; the next group continues with the command loop's state.  The output is line based; strings are
;; Lisp literals with newlines escaped, positions are 0-based (the texts are ASCII):
;;
;;   case NAME
;;   init TEXT POINT
;;   keys KEYS
;;   step COMMAND PREFIX-ARG KEYS TEXT POINT MARK ACTIVE MESSAGE
;;   error COMMAND PREFIX-ARG KEYS MESSAGE TEXT POINT MARK ACTIVE
;;   end
;;
;; COMMAND is the command as it started (prefix keys log as `universal-argument' and `digit-argument'),
;; PREFIX-ARG the prefix argument it ran with, MESSAGE the last non-empty message it showed (nil when
;; none, or when it cleared the echo area afterwards), ACTIVE whether the region stays active after it.
;; A key group starts unchained: its first command never sees an undo as `last-command'.  A group whose
;; keys start with `+' instead goes on as the command loop does after the error that ended the group
;; before: `last-command' is the `this-command' of the command that failed.

(require 'cl-lib)
(setq print-escape-newlines t)
(transient-mark-mode 1)

(defvar replay--message nil
  "The last non-empty message the running command showed.")

(defun replay--capture-message (show format-string &rest args)
  "Call SHOW (`message') with FORMAT-STRING and ARGS and remember what it showed."
  (let ((shown (apply show format-string args)))
    (setq replay--message (and (stringp shown) (not (string-empty-p shown)) shown))
    shown))

(advice-add 'message :around #'replay--capture-message)

(defun replay--pos (pos)
  "POS 0-based, or nil."
  (if pos (number-to-string (1- pos)) "nil"))

(defun replay--state ()
  "The buffer's text, point, mark and whether the region stays active after the command: the command
loop deactivates it after `post-command-hook' when `deactivate-mark' is set."
  (format "%S %s %s %s"
          (buffer-substring-no-properties (point-min) (point-max))
          (replay--pos (point))
          (replay--pos (mark t))
          (if (and (region-active-p) (not deactivate-mark)) "t" "nil")))

(defvar replay--command nil
  "The running command, its prefix argument and its keys, as `pre-command-hook' saw them.")

(defvar replay--failed nil
  "The `this-command' of the command whose error ended the last key group.")

(defun replay--pre ()
  ;; `command-execute' moves `prefix-arg' to `current-prefix-arg' only after this hook ran.
  (setq replay--message nil
        replay--command (list this-command prefix-arg
                              (key-description (this-command-keys-vector)))))

(defun replay--command-fields ()
  "The running command as COMMAND PREFIX-ARG KEYS."
  (pcase-let ((`(,command ,arg ,keys) replay--command))
    (format "%s %S %S" command arg keys)))

(defun replay--post ()
  ;; The command loop also runs the hook once as a macro starts, before any command.
  (when replay--command
    (princ (format "step %s %s %S\n" (replay--command-fields) (replay--state) replay--message))
    (setq replay--command nil)))

(defun replay-every-e-starred ()
  "One command that edits several places: a star before every \"e\"."
  (interactive)
  (save-excursion
    (goto-char (point-min))
    (while (search-forward "e" nil t)
      (backward-char)
      (insert "*")
      (forward-char))))

(defun replay-every-x-deleted ()
  "One command that deletes in several places: every \"x\"."
  (interactive)
  (save-excursion
    (goto-char (point-min))
    (while (search-forward "x" nil t)
      (delete-char -1))))

(defun replay-replace-four ()
  "One command that replaces: the four characters after point by \"WXYZ!!\"."
  (interactive)
  (delete-region (point) (+ (point) 4))
  (insert "WXYZ!!"))

(defun replay-goto (n)
  "Move point to the 0-based position N, the prefix argument (`C-/ 5 <f7>')."
  (interactive "p")
  (goto-char (1+ n)))

(keymap-global-set "<f5>" #'replay-every-e-starred)
(keymap-global-set "<f6>" #'replay-every-x-deleted)
(keymap-global-set "<f7>" #'replay-goto)
(keymap-global-set "<f8>" #'replay-replace-four)

(defun replay-case (name text point &rest groups)
  "Replay key GROUPS on TEXT with point at POINT (0-based) and print the log of case NAME."
  (princ (format "case %s\ninit %S %d\n" name text point))
  (let ((buffer (get-buffer-create "*undo-replay*")))
    (switch-to-buffer buffer)
    (fundamental-mode)
    (meow--enable)
    (meow--switch-state 'normal)
    (insert text)
    (goto-char (1+ point))
    (deactivate-mark)
    (set-marker (mark-marker) nil)
    (setq mark-ring nil
          buffer-undo-list nil
          pending-undo-list nil
          undo-in-region nil
          last-command nil
          this-command nil)
    (set-buffer-modified-p nil)
    (add-hook 'pre-command-hook #'replay--pre)
    (add-hook 'post-command-hook #'replay--post)
    (dolist (keys groups)
      (princ (format "keys %S\n" keys))
      (if (string-prefix-p "+" keys)
          (setq last-command replay--failed
                real-last-command replay--failed)
        (setq last-command nil
              real-last-command nil))
      (setq this-command nil)
      (condition-case err
          (execute-kbd-macro (kbd (string-remove-prefix "+" keys)))
        (error
         (princ (format "error %s %S %s\n" (replay--command-fields) (error-message-string err)
                        (replay--state)))
         (setq replay--failed this-command
               replay--command nil))))
    (remove-hook 'pre-command-hook #'replay--pre)
    (remove-hook 'post-command-hook #'replay--post)
    (princ "end\n")
    (set-buffer-modified-p nil)
    (kill-buffer buffer)))

;;; replay.el ends here
