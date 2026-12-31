;;; match.el --- match-object vectors from batch Emacs at ee91d77 -*- lexical-binding: t -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; What the configured adh-match.el (`m i`/`m a`, `m m`),
;; adh-mark-inside (`#`) and mark-sexp (`$`) do at sampled positions of each corpus file.
;;
;; Usage: HOME=$S/home ADH_COPY=$S/emacsd emacs --batch -l load.el -l match.el OUTDIR FILE...
;; (load.el is tests/vectors/lang/emacs/load.el; $S/emacsd a `git archive ee91d77` copy of the
;; configuration with elpa/, etc/ and var/treesit/ copied in.)
;;
;; Positions are 0-based character offsets.  A region is [beginning, end]; a jump is the point; an
;; error is "ERR:<message>".  Every probe starts from point at the position, no mark, no region and no
;; remembered match selection.
(require 'json)
(require 'cl-lib)
(transient-mark-mode 1)

(defvar mv-max-positions 160
  "Positions sampled per file at most: the token boundaries and line ends, thinned evenly.")

(defconst mv-pair-objects '(?\( ?\[ ?\{ ?< ?\" ?' ?` ?m ?*))
(defconst mv-tree-objects '(?f ?t ?a ?c ?T ?e ?x))

(defun mv-p (pos) (and pos (1- pos)))

(defun mv-err (err) (concat "ERR:" (error-message-string err)))

(defun mv-positions ()
  "Probe positions: syntax class changes, beginnings and ends of lines (golden.el's), thinned."
  (let (acc (prev-class nil))
    (save-excursion
      (goto-char (point-min))
      (let ((done nil))
        (while (not done)
          (let* ((c (char-after))
                 (cls (and c (syntax-class (syntax-after (point))))))
            (when (or (bolp) (eolp) (not (eql cls prev-class)))
              (push (point) acc))
            (setq prev-class cls))
          (if (eobp) (setq done t) (forward-char 1)))))
    (setq acc (nreverse acc))
    (when (> (length acc) mv-max-positions)
      (let ((stride (ceiling (/ (float (length acc)) mv-max-positions))) (i 0) out)
        (dolist (p acc) (when (= 0 (% i stride)) (push p out)) (cl-incf i))
        (setq acc (nreverse out))))
    acc))

(defmacro mv-at (pos &rest body)
  "Run BODY with point at POS and a fresh selection state; an error becomes its string."
  `(save-excursion
     (goto-char ,pos)
     (deactivate-mark)
     (set-marker (mark-marker) nil)
     (setq mark-ring nil
           last-command nil
           adh--match-last-selection nil)
     (condition-case err
         (progn ,@body)
       (error (mv-err err)))))

(defun mv-region ()
  (vector (mv-p (region-beginning)) (mv-p (region-end))))

(defun mv-object (object around count)
  "The region of OBJECT (AROUND or inside) with COUNT, or the error."
  (adh--match-select-object object around count)
  (mv-region))

(defun mv-counts (object)
  (if (memq object '(?w ?W ?p)) '(1 2 3) '(1 2)))

(defun mv-key (around object count)
  (format "%s%c%d" (if around "a" "i") object count))

(defun mv-sequence (pos steps)
  "The regions of STEPS (a list of (OBJECT . AROUND)) pressed one after another from POS."
  (mv-at pos
    (let (out (failed nil))
      (dolist (step steps)
        (unless failed
          (condition-case err
              (progn (adh--match-select-object (car step) (cdr step) 1)
                     (push (mv-region) out))
            (error (push (mv-err err) out) (setq failed t)))))
      (vconcat (nreverse out)))))

(defun mv-file (f outdir)
  (let ((buf (find-file-noselect f)) (res nil))
    (with-current-buffer buf
      (font-lock-ensure)
      (syntax-ppss-flush-cache (point-min))
      (let* ((positions (mv-positions))
             (objects (append mv-pair-objects '(?w ?W ?p)
                              (and (treesit-parser-list) mv-tree-objects)))
             (fallbacks (and (not (treesit-parser-list)) '(?f ?c))))
        (push (cons 'file (file-name-nondirectory f)) res)
        (push (cons 'mode (format "%s" major-mode)) res)
        (push (cons 'text (buffer-substring-no-properties (point-min) (point-max))) res)
        (push (cons 'parser (and (treesit-parser-list) t)) res)
        (push (cons 'positions (vconcat (mapcar #'mv-p positions))) res)
        (message "%s: %d positions, %s" f (length positions) major-mode)
        (let (cases)
          (dolist (object (append objects fallbacks))
            (dolist (around '(nil t))
              (dolist (count (mv-counts object))
                (push (cons (mv-key around object count)
                            (vconcat (mapcar (lambda (p) (mv-at p (mv-object object around count)))
                                             positions)))
                      cases))))
          (push (cons 'objects (nreverse cases)) res))
        (dolist (count '(1 2))
          (push (cons (intern (format "jump%d" count))
                      (vconcat (mapcar (lambda (p) (mv-at p (adh-match-jump count) (mv-p (point))))
                                       positions)))
                res))
        (push (cons 'mark_inside
                    (vconcat (mapcar (lambda (p) (mv-at p (adh-mark-inside) (mv-region))) positions)))
              res)
        (push (cons 'mark_sexp
                    (vconcat (mapcar (lambda (p)
                                       (mv-at p (setq this-command 'mark-sexp)
                                              (mark-sexp nil t)
                                              (vector (mv-p (point)) (mv-p (mark)))))
                                     positions)))
              res)
        ;; Repeated presses at every fourth position: twice, three times, around twice, around then
        ;; inside, for a pair, the nearest pair and (with a parser) a function and a type.
        (let ((some (cl-loop for p in positions for i from 0 when (= 0 (% i 4)) collect p))
              seqs)
          (dolist (object (append '(?\( ?m) (and (treesit-parser-list) '(?f ?t))))
            (dolist (kind `(("twice" . ((,object) (,object)))
                            ("thrice" . ((,object) (,object) (,object)))
                            ("around_twice" . ((,object . t) (,object . t)))
                            ("around_inside" . ((,object . t) (,object)))))
              (push (cons (format "%s%c" (car kind) object)
                          (vconcat (mapcar (lambda (p) (mv-sequence p (cdr kind))) some)))
                    seqs)))
          (push (cons 'sequence_positions (vconcat (mapcar #'mv-p some))) res)
          (push (cons 'sequences (nreverse seqs)) res)))
      (set-buffer-modified-p nil))
    (let ((out (expand-file-name (concat (file-name-nondirectory f) ".json") outdir)))
      (with-temp-file out
        (let ((json-encoding-pretty-print nil))
          (insert (json-encode (nreverse res)))))
      (message "wrote %s" out))
    (kill-buffer buf)))

(when (and command-line-args-left (file-directory-p (car command-line-args-left)))
  (let ((outdir (car command-line-args-left)))
    (dolist (f (cdr command-line-args-left))
      (condition-case err
          (mv-file (expand-file-name f) outdir)
        (error (message "FAILED %s: %S" f err)))))
  (setq command-line-args-left nil))
