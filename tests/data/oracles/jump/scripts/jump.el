;;; jump.el --- Record what the user's adh-jump.el does  -*- lexical-binding: t; coding: utf-8 -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;;; Commentary:

;; The `jump' oracle suite: drives lisp/adh-jump.el of the user's ~/.emacs.d at c8f3f09 through a
;; fixed sequence of commands in `emacs -Q --batch' and writes, after each step, the selected
;; window's location and every window's back and forward lists as JSON.
;;
;;   HOME=$S/home ADH_COPY=$S/emacsd emacs -Q --batch -l scripts/jump.el cases.json
;;
;; $S/emacsd is `git -C ~/.emacs.d archive c8f3f09 | tar -x -C $S/emacsd'; only lisp/adh-jump.el
;; is loaded from it, so the real ~/.emacs.d is never read or written.
;;
;; Batch Emacs has no command loop and no redisplay.  `oracle-key' stands in for the loop: it runs
;; a command with `call-interactively' (which is what makes `called-interactively-p' true, as for
;; a key), with `this-command' and the raw prefix argument bound, and reports an error or a quit
;; the way the loop shows it.  After every step it runs `window-configuration-change-hook', which
;; redisplay runs in a live Emacs after a window was deleted (adh-jump.el prunes there).
;;
;; Commands of `adh-jump-commands' that `emacs -Q' lacks (Consult's pickers, xref's other-window
;; search, the user's match jump) are stand-ins defined below under the same names, before
;; adh-jump.el advises those names: they do to point, windows and buffers what the real ones do,
;; without their UI.  The pivot of lisp/adh-functions.el is a stand-in too.
;;
;; Offsets are 0-based character offsets (Emacs positions minus one), lines 1-based, columns
;; 0-based; lines count from the start of the buffer, also when it is narrowed.  A history entry
;; whose buffer was killed reads {"buffer": null, "offset": null}.
;; Lists are newest first.  Windows are named w1, w2, ... in the order the script first sees them.

;;; Code:

(require 'cl-lib)
(require 'json)
(require 'tab-bar)

(defvar oracle-out (pop command-line-args-left)
  "The JSON file to write (taken off the command line so Emacs does not visit it).")
(unless oracle-out
  (error "Usage: emacs -Q --batch -l jump.el OUT.json"))

(defvar oracle-copy (getenv "ADH_COPY")
  "The `git archive' copy of ~/.emacs.d at c8f3f09.")
(defvar oracle-source (and oracle-copy (expand-file-name "lisp/adh-jump.el" oracle-copy))
  "The file under test.")
(unless (and oracle-source (file-readable-p oracle-source))
  (error "ADH_COPY must name a git-archive copy of ~/.emacs.d at c8f3f09"))

;;;; Stand-ins, defined before adh-jump.el advises their names

(defun adh--minibuffer-pivot-call (fn)
  "Stand in for lisp/adh-functions.el's pivot: call FN at once.
The real one aborts the minibuffer and calls FN from an idle timer, outside
any command; the oracle calls it only between commands, which is the same."
  (funcall fn))

(defvar oracle-picker nil
  "How the stand-in picker ends: (accept BUFFER-NAME OFFSET), or nil to quit.")

(defun consult-line ()
  "Stand in for a Consult picker: preview two candidates, then accept or quit.
The previews move point in the selected window, through plain calls and one
interactive command, and are undone before the answer, as Consult's are."
  (interactive)
  (let ((buffer (current-buffer))
        (start (point)))
    (switch-to-buffer (get-buffer "b.txt") t t)
    (goto-char (point-max))
    (call-interactively #'beginning-of-buffer)
    (switch-to-buffer buffer t t)
    (goto-char start)
    (pcase oracle-picker
      (`(accept ,name ,offset)
       (switch-to-buffer (get-buffer name) nil t)
       (goto-char (1+ offset)))
      (_ (signal 'quit nil)))))

(defun consult-buffer ()
  "Stand in for a picker that runs two listed commands interactively."
  (interactive)
  (let ((read-buffer-function (lambda (&rest _) "b.txt")))
    (call-interactively #'switch-to-buffer))
  (call-interactively #'end-of-buffer))

(defun consult-outline ()
  "Stand in for a navigation that modifies the buffer it stays in."
  (interactive)
  (save-excursion
    (goto-char (point-min))
    (insert "x")
    (delete-char -1))
  (forward-line 2))

(defun consult-project-buffer ()
  "Stand in for a navigation that modifies the buffer it leaves."
  (interactive)
  (save-excursion
    (goto-char (point-min))
    (insert "x")
    (delete-char -1))
  (switch-to-buffer (get-buffer "b.txt") nil t))

(defun consult-imenu ()
  "Stand in for a navigation that is not structural and fails after moving."
  (interactive)
  (goto-char (point-max))
  (user-error "Stand-in failure after moving"))

(defun adh-match-jump ()
  "Stand in for the user's structural match jump, quit after moving."
  (interactive)
  (goto-char (point-max))
  (signal 'quit nil))

(defun xref-find-definitions-other-window ()
  "Stand in for xref's other-window search: the definition shows in the next window."
  (interactive)
  (other-window 1)
  (switch-to-buffer (get-buffer "a.el") nil t)
  (goto-char (point-min))
  (search-forward "(defun beta")
  (goto-char (match-beginning 0)))

;;;; Commands outside `adh-jump-commands'

(defun oracle-wrapper ()
  "Move, then run a listed command interactively, as adh-dired-or-file does in Dired."
  (interactive)
  (forward-line 1)
  (call-interactively #'beginning-of-buffer))

(defun oracle-lisp-caller ()
  "Call a listed command as a function."
  (interactive)
  (with-no-warnings (end-of-buffer)))

(defun oracle-lisp-up ()
  "Call `backward-up-list' as a function where its second step fails."
  (interactive)
  (backward-up-list 2 t t))

;;;; The file under test

(load oracle-source nil t)

;;;; Recording

(defvar oracle-windows nil "Window objects and their names, in order of first sight.")
(defvar oracle-steps nil "The steps so far, newest first.")
(defvar oracle-case nil "The case the next steps belong to.")
(defvar oracle-wc nil "A saved window configuration.")
(defvar oracle-extra nil "Fields the next record adds, as an alist.")

(defun oracle-wname (window)
  "The name of WINDOW, naming it on first sight."
  (or (cdr (assq window oracle-windows))
      (let ((name (format "w%d" (1+ (length oracle-windows)))))
        (setq oracle-windows (append oracle-windows (list (cons window name))))
        name)))

(defun oracle-window (name)
  "The window named NAME."
  (car (rassoc name oracle-windows)))

(defun oracle-offset (pos)
  "POS as a 0-based offset, or nil."
  (and pos (1- pos)))

(defun oracle-entry (marker)
  "A history entry for MARKER."
  (let ((buffer (marker-buffer marker)))
    `((buffer . ,(and buffer (buffer-name buffer)))
      (offset . ,(and buffer (oracle-offset (marker-position marker)))))))

(defun oracle-histories ()
  "Every window's history, in order of first sight."
  (maphash (lambda (window _) (oracle-wname window)) adh--jump-histories)
  (vconcat
   (delq nil
         (mapcar
          (lambda (cell)
            (when-let* ((history (gethash (car cell) adh--jump-histories)))
              `((window . ,(cdr cell))
                (live . ,(if (window-live-p (car cell)) t :json-false))
                (back . ,(vconcat (mapcar #'oracle-entry (adh--jump-history-back history))))
                (forward . ,(vconcat (mapcar #'oracle-entry
                                             (adh--jump-history-forward history)))))))
          oracle-windows))))

(defun oracle-record (what prefix error note)
  "Record step WHAT with raw PREFIX, its ERROR message and NOTE."
  (let* ((window (selected-window))
         (buffer (window-buffer window))
         (point (window-point window))
         (mark (with-current-buffer buffer (mark t))))
    (push `((n . ,(1+ (length oracle-steps)))
            (case . ,oracle-case)
            (do . ,what)
            (prefix . ,prefix)
            (error . ,error)
            (window . ,(oracle-wname window))
            (windows . ,(vconcat (mapcar #'oracle-wname (window-list nil 'never))))
            (buffer . ,(buffer-name buffer))
            (offset . ,(oracle-offset point))
            (line . ,(with-current-buffer buffer (line-number-at-pos point t)))
            (col . ,(with-current-buffer buffer
                      (save-excursion (goto-char point) (current-column))))
            (mark . ,(oracle-offset mark))
            (narrowed . ,(if (with-current-buffer buffer (buffer-narrowed-p)) t :json-false))
            (histories . ,(oracle-histories))
            ,@oracle-extra
            ,@(and note `((note . ,note))))
          oracle-steps)
    (setq oracle-extra nil)))

(defun oracle-finish-step (what prefix error note)
  "End a step as the command loop and redisplay would, then record it."
  (set-buffer (window-buffer))
  (run-window-configuration-change-hook)
  (oracle-record what prefix error note))

(defun oracle-key (command &optional prefix note)
  "Run COMMAND as a key would, with raw PREFIX, and record it with NOTE."
  (set-buffer (window-buffer))
  (let ((error (condition-case err
                   (let ((current-prefix-arg prefix)
                         (this-command command)
                         (real-this-command command))
                     (call-interactively command)
                     nil)
                 (quit "Quit")
                 (error (error-message-string err)))))
    (setq last-command command)
    (oracle-finish-step (symbol-name command) prefix error note)))

(defun oracle-do (what fn &optional note)
  "Run FN between commands (no key) and record it as WHAT with NOTE."
  (set-buffer (window-buffer))
  (let ((error (condition-case err
                   (progn (funcall fn) nil)
                 (quit "Quit")
                 (error (error-message-string err)))))
    (oracle-finish-step what nil error note)))

(defun oracle-isearch (string how &optional new-string)
  "Search forward for STRING, then end as HOW says.
HOW is `exit' (RET), `cancel' (C-g on a match) or `suspend': edit the string
to NEW-STRING while the search is suspended, as M-e does, then exit."
  (isearch-forward nil t)
  (isearch-yank-string string)
  (pcase how
    ('exit (isearch-exit))
    ('cancel (isearch-cancel))
    ('suspend
     (with-isearch-suspended
      (setq isearch-new-string new-string
            isearch-new-message new-string))
     (isearch-exit))))

(defun oracle-goto (offset)
  "Move to OFFSET with `goto-char' (not a listed command), as a key would."
  (oracle-key 'goto-char (1+ offset) "goto-char is not a listed command"))

;;;; The texts

(defconst oracle-texts
  '(("a.el" . "(defun alpha (x)
  (let ((y (* x 2)))
    (list x y)))

(defun beta ()
  \"Needle in beta.\"
  (alpha 1))

;; end of a.el
")
    ("b.txt" . "First paragraph, line one.
First paragraph, line two.

Second paragraph has the needle.
Second paragraph, last line.

Third paragraph.
")
    ("c.txt" . "Line one of c.
Line two of c.
Line three of c.
"))
  "The buffers, by name.")

(dolist (cell oracle-texts)
  (with-current-buffer (get-buffer-create (car cell))
    (insert (cdr cell))
    (if (string-suffix-p ".el" (car cell)) (emacs-lisp-mode) (text-mode))
    (goto-char (point-min))))

(defun oracle-switch-to (name)
  "Show buffer NAME in the selected window through the minibuffer's answer."
  (let ((read-buffer-function (lambda (&rest _) name)))
    (oracle-key 'switch-to-buffer nil (format "read-buffer answers %s" name))))

;;;; The sequence

(setq oracle-case "setup")
(switch-to-buffer (get-buffer "a.el"))
(oracle-record "show a.el in w1 (not recorded: no key)" nil nil nil)

(setq oracle-case "record")
(oracle-key 'goto-line 5 "goto-line with a numeric prefix reads no line number")
(oracle-key 'forward-sexp)
(oracle-key 'forward-char nil "not a listed command: nothing recorded")
(oracle-key 'beginning-of-buffer)
(oracle-switch-to "b.txt")
(oracle-key 'forward-paragraph)

(setq oracle-case "back_forward")
(oracle-key 'adh-jump-backward)
(oracle-key 'adh-jump-backward nil "crosses into a.el")
(oracle-key 'adh-jump-forward)
(oracle-key 'adh-jump-forward)
(oracle-key 'adh-jump-forward nil "the forward list is empty")

(setq oracle-case "counts")
(oracle-key 'adh-jump-backward 3 "three steps; each pushes the position it leaves")
(oracle-key 'adh-jump-backward -1 "a negative count steps forward")
(oracle-key 'adh-jump-backward 0 "a zero count does nothing")

(setq oracle-case "new_jump_truncates")
(oracle-key 'end-of-buffer nil "a new jump clears the forward list")
(oracle-key 'adh-jump-forward)

(setq oracle-case "duplicates")
(oracle-key 'beginning-of-buffer)
(oracle-goto (with-current-buffer "a.el" (1- (point-max))))
(oracle-key 'beginning-of-buffer nil "the origin equals the newest entry: merged, not added")
(oracle-goto (with-current-buffer "a.el" (1- (point-max))))
(oracle-key 'adh-jump-backward nil "the newest entry is where point is: dropped, the next one visited")

(setq oracle-case "not_recorded")
(oracle-key 'forward-line)
(oracle-key 'oracle-lisp-caller nil "a listed command called as a function")
(oracle-do "end-of-buffer in the minibuffer window"
           (lambda ()
             (with-selected-window (minibuffer-window)
               (let ((this-command 'end-of-buffer))
                 (call-interactively #'end-of-buffer))))
           "commands run in the minibuffer are not recorded")
(oracle-goto 30)
(oracle-key 'oracle-wrapper nil "an unlisted command moves a line, then runs a listed one: the origin is where the listed one started")

(setq oracle-case "nested")
(oracle-key 'consult-buffer nil "two listed commands run inside a listed one: one entry")

(setq oracle-case "picker")
(setq oracle-picker '(accept "a.el" 20))
(oracle-key 'consult-line nil "previews moved point and ran a listed command: only the answer counts")
(setq oracle-picker nil)
(oracle-key 'consult-line nil "quit after previews: nothing recorded")

(setq oracle-case "pivot")
(oracle-do "adh--minibuffer-pivot-call: b.txt at offset 10, by plain calls"
           (lambda ()
             (adh--minibuffer-pivot-call
              (lambda ()
                (switch-to-buffer (get-buffer "b.txt") nil t)
                (goto-char 11))))
           "a pivot's deferred call is a navigation of its own")

(setq oracle-case "modified")
(oracle-key 'consult-outline nil "the buffer changed and stayed: not a navigation")
(oracle-switch-to "a.el")
(oracle-key 'consult-project-buffer nil "the buffer it left changed: recorded")

(setq oracle-case "errors")
(oracle-key 'consult-imenu nil "not structural: point stays where the failure left it, nothing recorded")
(oracle-switch-to "a.el")
(oracle-goto 7)
(oracle-key 'backward-up-list 2 "structural: the second step fails, point goes back to the origin")
(oracle-key 'oracle-lisp-up nil "the same call as a function: point stays where the failure left it")
(oracle-goto 7)
(oracle-key 'adh-match-jump nil "structural, quit after moving: the origin comes back")

(setq oracle-case "isearch")
(oracle-switch-to "b.txt")
(oracle-key 'beginning-of-buffer)
(oracle-do "isearch needle, RET" (lambda () (oracle-isearch "needle" 'exit)))
(oracle-do "isearch paragraph, C-g" (lambda () (oracle-isearch "paragraph" 'cancel))
           "a cancelled search is not recorded")
(oracle-key 'beginning-of-buffer)
(oracle-do "isearch First, M-e to Third, RET" (lambda () (oracle-isearch "First" 'suspend "Third"))
           "the suspension keeps the search's origin: one entry, from where the search began")

(setq oracle-case "killed_buffer")
(oracle-switch-to "c.txt")
(oracle-key 'goto-line 3)
(oracle-switch-to "a.el")
(oracle-do "kill-buffer c.txt" (lambda () (kill-buffer "c.txt"))
           "its entries stay, pointing nowhere")
(oracle-key 'adh-jump-backward nil "entries in the killed buffer are dropped on the way")
(oracle-key 'adh-jump-forward)

(setq oracle-case "deleted_text")
(oracle-switch-to "b.txt")
(oracle-key 'goto-line 4)
(oracle-key 'end-of-buffer)
(oracle-do "delete lines 3-5 of b.txt"
           (lambda ()
             (with-current-buffer "b.txt"
               (save-excursion
                 (goto-char (point-min))
                 (forward-line 2)
                 (delete-region (point) (progn (forward-line 3) (point)))))
             (setq oracle-extra `((text . ,(with-current-buffer "b.txt" (buffer-string))))))
           "the entry inside the deleted text moves to where the text was")
(oracle-key 'adh-jump-backward)

(setq oracle-case "limit")
(oracle-key 'adh-jump-clear nil "this window's history only")
(oracle-switch-to "a.el")
(oracle-do "setq adh-jump-history-length 3" (lambda () (setq adh-jump-history-length 3)))
(dolist (line '(2 3 4 5 6))
  (oracle-key 'goto-line line))
(oracle-key 'adh-jump-backward 4 "the fourth step finds no earlier jump; the first three stay done")
(oracle-key 'goto-line 9 "a new jump clears the forward list")
(oracle-do "setq adh-jump-history-length 0" (lambda () (setq adh-jump-history-length 0)))
(oracle-key 'goto-line 1 "zero discards every position")
(oracle-key 'adh-jump-backward)
(oracle-do "setq adh-jump-history-length 100" (lambda () (setq adh-jump-history-length 100)))

(setq oracle-case "narrowed")
(oracle-key 'goto-line 2)
(oracle-do "narrow a.el to lines 5-7"
           (lambda ()
             (with-current-buffer "a.el"
               (narrow-to-region (save-excursion (goto-char (point-min)) (forward-line 4) (point))
                                 (save-excursion (goto-char (point-min)) (forward-line 7) (point)))))
           "point was outside: narrowing moves it to the start of the region")
(oracle-key 'adh-jump-backward nil "the entry lies outside the accessible part: widened")

(setq oracle-case "dedicated")
(oracle-switch-to "b.txt")
(oracle-do "dedicate w1 to b.txt" (lambda () (set-window-dedicated-p nil t)))
(oracle-key 'adh-jump-backward nil "crossing buffers fails in a strongly dedicated window; the entry stays")
(oracle-do "undedicate w1" (lambda () (set-window-dedicated-p nil nil)))
(oracle-key 'adh-jump-backward)

(setq oracle-case "windows")
(oracle-switch-to "b.txt")
(oracle-key 'end-of-buffer)
(oracle-key 'split-window-below nil "the new window starts with an empty history")
(oracle-do "select the new window" (lambda () (select-window (next-window))))
(oracle-key 'adh-jump-backward)
(oracle-do "select w1" (lambda () (select-window (oracle-window "w1"))))
(oracle-key 'xref-find-definitions-other-window nil "recorded in the window it lands in")
(oracle-key 'adh-jump-backward nil "the other window shows the origin's buffer at the origin")
(oracle-key 'delete-window nil "the history goes with the window")
(oracle-key 'split-window-below)
(oracle-do "select the new window" (lambda () (select-window (next-window))))
(oracle-key 'beginning-of-buffer)
(oracle-do "save the window configuration, delete the selected window"
           (lambda ()
             (setq oracle-wc (current-window-configuration))
             (delete-window)))
(oracle-do "set-window-configuration (as tab-bar-history-back does)"
           (lambda () (set-window-configuration oracle-wc))
           "the same window object is live again, with an empty history")
(oracle-do "select w1" (lambda () (select-window (oracle-window "w1"))))
(oracle-key 'delete-other-windows)
(oracle-do "tab-bar-new-tab" (lambda () (tab-bar-mode 1) (tab-bar-new-tab))
           "w1 is no longer live: its history is pruned")
(oracle-do "tab-bar-switch-to-prev-tab" (lambda () (tab-bar-switch-to-prev-tab))
           "w1 is back, with an empty history")
(oracle-key 'adh-jump-backward)
(oracle-key 'beginning-of-buffer)
(oracle-key 'adh-jump-clear 4 "a prefix clears every window")

;;;; Output

(defun oracle-sha256 (file)
  "The SHA-256 of FILE's bytes."
  (with-temp-buffer
    (set-buffer-multibyte nil)
    (insert-file-contents-literally file)
    (secure-hash 'sha256 (current-buffer))))

(let ((json-encoding-pretty-print t)
      (json-encoding-default-indentation "  "))
  (with-temp-file oracle-out
    (insert
     (json-encode
      `((suite . "jump")
        (config_revision . "c8f3f09")
        (file . "lisp/adh-jump.el")
        (file_sha256 . ,(oracle-sha256 oracle-source))
        (emacs . ,emacs-version)
        (history_length . ,(default-value 'adh-jump-history-length))
        (texts . ,(vconcat (mapcar (lambda (cell) `((buffer . ,(car cell)) (text . ,(cdr cell))))
                                   oracle-texts)))
        (steps . ,(vconcat (reverse oracle-steps))))))
    (insert "\n")))

(message "jump oracle: %d steps written to %s" (length oracle-steps) oracle-out)

;;; jump.el ends here
