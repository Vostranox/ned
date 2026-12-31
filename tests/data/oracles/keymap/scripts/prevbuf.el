;;; prevbuf.el --- buffer cycling and the fallbacks of kill and quit-window, with the configuration loaded  -*- lexical-binding: t; -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; Run after load.el (SANDBOX=<git archive copy>, HOME=<scratch>): the user's switch-to-prev-buffer-skip
;; and buffer predicate decide. One window shows a.txt, *m* (a hidden name), a Dired buffer and c.txt in
;; turn; then M-h, M-h, M-i, a kill, bury-buffer and quit-window, and a kill that leaves only hidden
;; buffers; then the same kill in the first of two windows. Dired buffers print as `<dired>`, so the
;; output does not depend on the scratch path.
(require 'dired)
(defun pb-name (buffer)
  (if (with-current-buffer buffer (derived-mode-p 'dired-mode)) "<dired>" (buffer-name buffer)))
(defun pb-show (label) (princ (format "%s\t%s\n" label (pb-name (window-buffer)))))
(let ((dir (file-name-as-directory (expand-file-name "pb" (getenv "HOME")))))
  (make-directory dir t)
  (delete-other-windows)
  (set-window-prev-buffers nil nil) (set-window-next-buffers nil nil)
  (let ((a (find-file-noselect (expand-file-name "a.txt" dir)))
        (m (get-buffer-create "*m*"))
        (d (dired-noselect dir))
        (c (find-file-noselect (expand-file-name "c.txt" dir))))
    (switch-to-buffer a) (switch-to-buffer m) (switch-to-buffer d) (switch-to-buffer c)
    (previous-buffer) (pb-show "M-h from c.txt (the window showed a.txt *m* <dired>)")
    (previous-buffer) (pb-show "M-h again")
    (next-buffer) (pb-show "M-i")
    (switch-to-buffer c)
    (kill-buffer c) (pb-show "kill c.txt")
    (switch-to-buffer m) (bury-buffer) (pb-show "bury *m*")
    (switch-to-buffer m) (quit-window) (pb-show "quit-window in *m*")
    (switch-to-buffer a) (kill-buffer a)
    (pb-show "kill a.txt, the last buffer that is not hidden")
    (princ (format "live\t%s\n"
                   (mapconcat #'pb-name
                              (seq-remove (lambda (b) (string-prefix-p " " (buffer-name b))) (buffer-list))
                              " ")))
    ;; The first window showed *m* then e.txt, the second *n* then *k*. Killing e.txt in the first, the
    ;; last buffer that is not hidden, leaves `switch-to-prev-buffer' nothing to show, and `kill-buffer'
    ;; shows `other_buffer_safely''s pick: the first live buffer of `buffer-list', the most recently
    ;; selected one, also when the other window shows it.
    (let ((e (find-file-noselect (expand-file-name "e.txt" dir)))
          (n (get-buffer-create "*n*"))
          (k (get-buffer-create "*k*"))
          (w1 (selected-window))
          (w2 (split-window-below)))
      (dolist (w (list w1 w2)) (set-window-prev-buffers w nil) (set-window-next-buffers w nil))
      (switch-to-buffer m) (switch-to-buffer e)
      (select-window w2) (switch-to-buffer n) (switch-to-buffer k)
      (select-window w1) (kill-buffer e)
      (princ (format "two windows: kill e.txt in the first (it showed *m*, the second *n* then *k*)\t%s %s\n"
                     (pb-name (window-buffer w1)) (pb-name (window-buffer w2)))))))
(princ (format "skip=%S\n" switch-to-prev-buffer-skip))
