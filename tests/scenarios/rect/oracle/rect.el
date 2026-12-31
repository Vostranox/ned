;;; rect.el --- The rectangle oracle  -*- lexical-binding: t -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; What Emacs' rect.el does for the rectangle commands ned ports: every case is a
;; buffer, point and mark (0-based character offsets), maybe `killed-rectangle', and a command run as
;; the command loop runs it (`this-command', `last-command', the prefix argument, and the region
;; deactivated after a change).  Its record holds, after every press, the text, point, mark, whether
;; the region and the rectangle are active, `killed-rectangle', the error and the prompt.  Messages are
;; recorded too, but batch Emacs has no echo area: a minor mode's "enabled" line, which an earlier
;; message of the same command hides interactively, is always there.
;;
;; Run with HOME redirected into a scratch directory (tests/data/oracles/README.md); no init file is read:
;;   HOME=$S emacs -Q --batch -l rect.el > rect.json
;; The settings that matter: `indent-tabs-mode' nil and `tab-width' 4; a case may turn
;; `indent-tabs-mode' on.

(require 'rect)
(require 'json)

(transient-mark-mode 1)
(setq-default indent-tabs-mode nil tab-width 4)

(defvar ned-rect--messages nil "The messages of the running case, newest first.")
(defvar ned-rect--prompt nil "The prompt the running case read a string with.")

(advice-add 'message :before
            (lambda (format &rest args)
              (when format
                (push (apply #'format-message format args) ned-rect--messages))))

(defconst ned-rect--cases
  '((:name "kill" :text "abcdef\nghijkl\nmnopqr\n" :point 18 :mark 1 :command kill-rectangle)
    (:name "kill-reversed" :text "abcdef\nghijkl\nmnopqr\n" :point 1 :mark 18 :command kill-rectangle)
    (:name "kill-other-diagonal" :text "abcdef\nghijkl\nmnopqr\n" :point 15 :mark 4
           :command kill-rectangle)
    (:name "kill-short-line" :text "abcdef\na\nabcdef\n" :point 13 :mark 1 :command kill-rectangle)
    (:name "kill-short-line-fill" :text "abcdef\na\nabcdef\n" :point 13 :mark 1 :prefix (4)
           :command kill-rectangle)
    (:name "kill-partial-line" :text "abcdef\nab\nabcdef\n" :point 14 :mark 1 :command kill-rectangle)
    (:name "kill-empty-line-fill" :text "abcdef\n\nabcdef\n" :point 12 :mark 1 :prefix (4)
           :command kill-rectangle)
    (:name "kill-tab-left" :text "a\tbcdef\nabcdefgh\n" :point 4 :mark 10 :command kill-rectangle)
    (:name "kill-tab-right" :text "abcdefgh\nab\tcdefg\n" :point 10 :mark 3 :command kill-rectangle)
    (:name "kill-wide" :text "a日本語b\nabcdefgh\n" :point 8 :mark 3 :command kill-rectangle)
    (:name "kill-read-only" :text "abcdef\nghijkl\n" :point 10 :mark 1 :read-only t
           :command kill-rectangle)
    (:name "kill-last-line" :text "abcdef\nghij" :point 11 :mark 1 :command kill-rectangle)
    (:name "kill-zero-width" :text "abcdef\nghijkl\nmnopqr\n" :point 16 :mark 2 :command kill-rectangle)
    (:name "yank" :text "abcdef\nghijkl\nmnopqr\n" :point 1 :killed ("XY" "ZW") :command yank-rectangle)
    (:name "yank-pad" :text "abcdef\na\n\nxyz\n" :point 3 :killed ("12" "34" "56") :command yank-rectangle)
    (:name "yank-past-end" :text "abc\nde" :point 1 :killed ("1" "2" "3" "4") :command yank-rectangle)
    (:name "yank-past-final-newline" :text "abc\n" :point 2 :killed ("1" "2" "3") :command yank-rectangle)
    (:name "yank-tab" :text "abcdef\n\tx\n" :point 2 :killed ("1" "2") :command yank-rectangle)
    (:name "yank-tabs-mode" :text "abcdef\nab\n" :point 6 :killed ("1" "2") :tabs t :command yank-rectangle)
    (:name "yank-empty-parts" :text "ab\n" :point 1 :killed ("" "" "") :command yank-rectangle)
    (:name "yank-nothing" :text "abc" :point 1 :command yank-rectangle)
    (:name "open" :text "abcdef\nghijkl\n" :point 10 :mark 1 :command open-rectangle)
    (:name "open-other-diagonal" :text "abcdef\nghijkl\n" :point 8 :mark 3 :command open-rectangle)
    (:name "open-short" :text "abcdef\na\n\nab\nabcdef\n" :point 16 :mark 1 :command open-rectangle)
    (:name "open-short-fill" :text "abcdef\na\n\nab\nabcdef\n" :point 16 :mark 1 :prefix (4)
           :command open-rectangle)
    (:name "open-tabs-mode" :text "abcdefgh\nabcdefgh\n" :point 15 :mark 1 :tabs t :command open-rectangle)
    (:name "open-tab-left" :text "a\tbcdef\nabcdefgh\n" :point 4 :mark 10 :command open-rectangle)
    (:name "insert-string" :text "abcd\nefgh\nijkl" :point 10 :mark 0 :rect t :string "XY"
           :command string-insert-rectangle)
    (:name "insert-string-right" :text "abcdef\nghijkl\n" :point 10 :mark 1 :string "--"
           :command string-insert-rectangle)
    (:name "insert-string-pad" :text "abcdef\n\nab\n" :point 10 :mark 3 :string ">>"
           :command string-insert-rectangle)
    (:name "insert-string-history" :text "abcdef\nghijkl\n" :point 10 :mark 1 :string "Q" :history ("Q")
           :command string-insert-rectangle)
    (:name "insert-string-read-only" :text "abcdef\nghijkl\n" :point 10 :mark 1 :string "Q" :read-only t
           :command string-insert-rectangle)
    (:name "corners" :text "abcdef\nghijkl\nmnopqr\n" :point 15 :mark 4 :rect t :presses 5
           :command rectangle-exchange-point-and-mark)
    (:name "corners-ragged" :text "abcdefgh\nab\n" :point 10 :mark 6 :rect t :presses 2
           :command rectangle-exchange-point-and-mark)
    (:name "corners-prefix" :text "abcdef\nghijkl\n" :point 10 :mark 1 :rect t :prefix (4)
           :command rectangle-exchange-point-and-mark)
    (:name "toggle-sets-mark" :text "abcdef" :point 2 :command rectangle-mark-mode)
    (:name "toggle-active-region" :text "abcdef" :point 4 :mark 1 :command rectangle-mark-mode)
    (:name "toggle-off" :text "abcdef" :point 4 :mark 1 :rect t :command rectangle-mark-mode)
    (:name "toggle-prefix-on" :text "abcdef" :point 4 :mark 1 :rect t :prefix (4)
           :command rectangle-mark-mode)
    (:name "toggle-prefix-off" :text "abcdef" :point 4 :mark 1 :prefix - :command rectangle-mark-mode)
    (:name "toggle-zero-off" :text "abcdef" :point 4 :mark 1 :rect t :prefix 0 :command rectangle-mark-mode))
  "The cases: text, point, mark and the region (active when a mark is given), the rectangle, the killed
rectangle, `indent-tabs-mode', a read-only buffer, the string read and the string history.")

(defun ned-rect--offset (pos)
  "POS as a 0-based character offset, or nil."
  (and pos (1- pos)))

(defun ned-rect--state (err)
  "The state of the current buffer after a press that signalled ERR (nil when none)."
  `((text . ,(buffer-substring-no-properties (point-min) (point-max)))
    (point . ,(ned-rect--offset (point)))
    (mark . ,(ned-rect--offset (mark t)))
    (active . ,(if (region-active-p) t :json-false))
    (rect . ,(if (bound-and-true-p rectangle-mark-mode) t :json-false))
    (killed . ,(and killed-rectangle (vconcat killed-rectangle)))
    (error . ,err)
    (prompt . ,ned-rect--prompt)))

(defun ned-rect--press (command prefix string)
  "Runs COMMAND as one press of the command loop with PREFIX; a prompt reads STRING.
Returns the error message, or nil."
  (setq this-command command
        ned-rect--prompt nil)
  (let ((current-prefix-arg prefix)
        (deactivate-mark nil)
        err)
    (cl-letf (((symbol-function 'read-string)
               (lambda (prompt &rest _) (setq ned-rect--prompt prompt) string)))
      (condition-case e
          (call-interactively command)
        (error (setq err (error-message-string e)))))
    ;; The command loop deactivates the region after a command that changed the buffer, unless the
    ;; command signalled an error.
    (when (and deactivate-mark (not err))
      (deactivate-mark))
    (setq last-command this-command)
    err))

(defun ned-rect--run (case)
  "The record of CASE."
  (with-temp-buffer
    (setq indent-tabs-mode (plist-get case :tabs))
    (insert (plist-get case :text))
    (goto-char (1+ (plist-get case :point)))
    (let ((mark (plist-get case :mark)))
      (when mark
        (push-mark (1+ mark) t t)))
    (when (plist-get case :rect)
      (rectangle-mark-mode 1))
    (setq killed-rectangle (plist-get case :killed)
          string-rectangle-history (plist-get case :history)
          buffer-read-only (plist-get case :read-only)
          ned-rect--messages nil
          last-command nil)
    (let (states)
      (dotimes (_ (or (plist-get case :presses) 1))
        (let ((err (ned-rect--press (plist-get case :command) (plist-get case :prefix)
                                    (plist-get case :string))))
          (push (ned-rect--state err) states)))
      `((name . ,(plist-get case :name))
        (input . ,(ned-rect--input case))
        (states . ,(vconcat (nreverse states)))
        (messages . ,(vconcat (nreverse ned-rect--messages)))))))

(defun ned-rect--input (case)
  "CASE as its record carries it: the prefix argument as `prefix-numeric-value' sees it, and raw."
  (let ((prefix (plist-get case :prefix)))
    `((command . ,(symbol-name (plist-get case :command)))
      (text . ,(plist-get case :text))
      (point . ,(plist-get case :point))
      (mark . ,(plist-get case :mark))
      (rect . ,(if (plist-get case :rect) t :json-false))
      (prefix . ,(and prefix (prefix-numeric-value prefix)))
      (raw . ,(if (consp prefix) t :json-false))
      (killed . ,(and (plist-get case :killed) (vconcat (plist-get case :killed))))
      (tabs . ,(if (plist-get case :tabs) t :json-false))
      (read_only . ,(if (plist-get case :read-only) t :json-false))
      (string . ,(plist-get case :string))
      (history . ,(and (plist-get case :history) (vconcat (plist-get case :history))))
      (presses . ,(or (plist-get case :presses) 1)))))

(princ (json-encode (vconcat (mapcar #'ned-rect--run ned-rect--cases))))
(terpri)

;;; rect.el ends here
