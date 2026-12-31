;;; record.el --- Emacs' compilation header and footer, for ned's `golden compile-ui'  -*- lexical-binding: t -*-

;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox

;; Runs `compilation-start' on each case of CASES-FILE (a JSON array of {name, dir, command, start,
;; duration}) and writes the compilation buffer to OUT-DIR/NAME.txt and `mode-line-process' to
;; OUT-DIR/NAME.mode-line.  `float-time' and `current-time-string' (without arguments) return the case's
;; start while the header is written and START + DURATION while the footer is, so the dates and
;; durations are known; everything else is compile.el's own.
;;
;; Usage: HOME=$S/home TZ=... SHELL=/bin/sh emacs -Q --batch -l record.el CASES-FILE OUT-DIR

(require 'compile)
(require 'json)

(defvar ned-now nil
  "The time `float-time' and `current-time-string' report while set.")

(defvar ned-end nil
  "The time of the current case's end.")

(advice-add 'float-time :around
            (lambda (orig &rest args)
              (if (and ned-now (null (car args))) ned-now (apply orig args))))

(advice-add 'current-time-string :around
            (lambda (orig &rest args)
              (if (and ned-now (null (car args)))
                  (funcall orig (seconds-to-time ned-now) (cadr args))
                (apply orig args))))

(advice-add 'compilation-handle-exit :around
            (lambda (orig &rest args)
              (let ((ned-now ned-end))
                (apply orig args))))

(defun ned-mode-line (form)
  "FORM, a mode-line construct, as text (`format-mode-line' needs a window in batch)."
  (cond ((stringp form) (substring-no-properties form))
        ((and (symbolp form) form (boundp form)) (ned-mode-line (symbol-value form)))
        ((eq (car-safe form) :propertize) (ned-mode-line (cadr form)))
        ((eq (car-safe form) :eval) (ned-mode-line (eval (cadr form) t)))
        ((consp form) (mapconcat #'ned-mode-line form ""))
        (t "")))

(defun ned-record (case out)
  "Runs CASE and writes its buffer and mode line under OUT."
  (let* ((name (alist-get 'name case))
         (start (float (alist-get 'start case)))
         (default-directory (file-name-as-directory (expand-file-name (alist-get 'dir case))))
         (buffer (let ((ned-now start))
                   (compilation-start (alist-get 'command case))))
         (proc (get-buffer-process buffer)))
    (setq ned-end (+ start (alist-get 'duration case)))
    (while (memq proc compilation-in-progress)
      (accept-process-output nil 0.05))
    (with-current-buffer buffer
      (let ((coding-system-for-write 'utf-8-unix))
        (write-region (point-min) (point-max) (expand-file-name (concat name ".txt") out) nil 'silent)
        (write-region (ned-mode-line mode-line-process) nil
                      (expand-file-name (concat name ".mode-line") out) nil 'silent)))
    (kill-buffer buffer)))

(let ((cases (json-read-file (nth 0 command-line-args-left)))
      (out (file-name-as-directory (expand-file-name (nth 1 command-line-args-left)))))
  (setq compilation-scroll-output t)
  (mapc (lambda (case) (ned-record case out)) cases))

;;; record.el ends here
