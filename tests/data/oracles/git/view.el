;;; view.el --- Dump what the user sees in magit buffers  -*- lexical-binding: t -*-
;; Loads driver.el's preamble only (no phases), then dumps visible text.

(defvar research-root (file-name-directory load-file-name))
(defvar research-repo (expand-file-name (car command-line-args-left)))
(setenv "PHASES" "status-create")
(defvar research-no-exit t)
(load (expand-file-name "driver.el" research-root) nil t)

(defun research-visible-text ()
  "Return the visible text of the current buffer.
Collapsed section headings are suffixed with \" [>]\", expanded
headings with children with \" [v]\"."
  (let ((out nil) (pos (point-min)))
    (while (< pos (point-max))
      (let ((next (next-single-char-property-change pos 'invisible)))
        (unless (invisible-p pos)
          (push (buffer-substring-no-properties pos next) out))
        (setq pos next)))
    (let ((text (apply #'concat (nreverse out))))
      text)))

(defun research-section-tree (section depth)
  (let ((s (format "%s%s %S%s\n" (make-string (* 2 depth) ?\s)
                   (oref section type)
                   (let ((v (oref section value)))
                     (if (stringp v) v (and v (format "%s" v))))
                   (if (oref section hidden) "  [hidden]" ""))))
    (concat s (mapconcat (lambda (c) (research-section-tree c (1+ depth)))
                         (oref section children) ""))))

(let ((default-directory research-repo))
  (magit-status-setup-buffer research-repo)
  (with-current-buffer (magit-get-mode-buffer 'magit-status-mode)
    (princ (format "BUFFER NAME (before user rename hook): %s\n" (buffer-name)))
    (princ "---- visible text ----\n")
    (princ (research-visible-text))
    (princ "---- section tree ----\n")
    (princ (research-section-tree magit-root-section 0))
    (princ "---- point is on line ----\n")
    (princ (format "%d: %s\n" (line-number-at-pos)
                   (buffer-substring-no-properties (line-beginning-position)
                                                   (line-end-position))))
    (magit-section-show-level-4-all)
    (princ "---- after M-4 (show-level-4-all) ----\n")
    (princ (research-visible-text))))
(kill-emacs 0)
