;;; golden.el --- generate language-layer golden vectors from batch Emacs -*- lexical-binding: t -*-
;; Usage: emacs --batch -l load.el -l golden.el OUTDIR FILE...
;; Positions in the output are 0-based character offsets (Emacs point - 1).
(require 'json)
(require 'cl-lib)
(transient-mark-mode 1)

(defvar gl-max-positions 900)

(defun gl-p (pos) (and pos (1- pos)))

(defun gl-err (err) (concat "ERR:" (error-message-string err)))

(defun gl-positions ()
  "Probe positions: token boundaries (syntax class changes), bol/eol."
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
    (when (> (length acc) gl-max-positions)
      (let ((stride (ceiling (/ (float (length acc)) gl-max-positions))) (i 0) out)
        (dolist (p acc) (when (= 0 (% i stride)) (push p out)) (cl-incf i))
        (setq acc (nreverse out))))
    acc))

(defmacro gl-at (pos &rest body)
  "Run BODY with point at POS, region inactive, fresh command state."
  `(save-excursion
     (goto-char ,pos)
     (deactivate-mark)
     (set-marker (mark-marker) nil)
     (setq mark-ring nil)
     (setq last-command nil)
     (condition-case err
         (progn ,@body)
       (error (gl-err err)))))

(defun gl-cmd (cmd)
  "Call CMD interactively (resolving remaps) and return 0-based point."
  (let* ((real (or (command-remapping cmd) cmd)))
    (setq this-command real)
    (call-interactively real)
    (gl-p (point))))

(defun gl-mode-sexp (n)
  "Move over N sexps with the mode's own `forward-sexp-function'; return 0-based point.
The configuration advises `forward-sexp' to use the syntax table only (ee91d77,
`adh-syntax-only'), so the mode's answer comes from calling the function as the
unadvised `forward-sexp' does."
  (funcall (or forward-sexp-function #'forward-sexp-default-function) n)
  (gl-p (point)))

(defun gl-region ()
  (if (and (mark t) mark-active)
      (vector (gl-p (point)) (gl-p (mark t)))
    (vector (gl-p (point)) nil)))

(defvar gl--text nil "Original file text for fresh buffers.")
(defvar gl--file nil "Original file name for fresh buffers.")

(defmacro gl-modify (&rest body)
  "Run BODY in a fresh buffer holding the original text in the file's major mode.
Every probe starts from pristine state (no stale syntax or parser caches)."
  `(let ((inhibit-message t))
     (with-temp-buffer
       (insert gl--text)
       (let ((buffer-file-name gl--file))
         (set-auto-mode)
         (setq buffer-file-name nil))
       (buffer-enable-undo)
       (goto-char (point-min))
       (deactivate-mark)
       (setq last-command nil)
       (condition-case err (progn ,@body) (error (gl-err err))))))

(defun gl-line-text (&optional n)
  (buffer-substring-no-properties (line-beginning-position n) (line-end-position n)))

(defun gl-goto-line (i)
  (goto-char (point-min))
  (forward-line i))

(defun gl-indent-string ()
  (save-excursion
    (back-to-indentation)
    (buffer-substring-no-properties (line-beginning-position) (point))))

(defun gl-set-indentation (str)
  (save-excursion
    (beginning-of-line)
    (delete-region (point) (progn (skip-chars-forward " \t") (point)))
    (insert str)))

(defun gl-strip-all ()
  (save-excursion
    (goto-char (point-min))
    (while (not (eobp))
      (delete-region (point) (progn (skip-chars-forward " \t") (point)))
      (forward-line 1))))

(defun gl-file (f outdir)
  (let* ((buf (find-file-noselect f))
         (res nil))
    (with-current-buffer buf
      (font-lock-ensure)
      (syntax-ppss-flush-cache (point-min))
      (setq gl--text (buffer-substring-no-properties (point-min) (point-max))
            gl--file (buffer-file-name))
      (let* ((positions (gl-positions))
             (nlines (count-lines (point-min) (point-max)))
             (lines (number-sequence 0 (1- nlines))))
        (push (cons 'file (file-name-nondirectory f)) res)
        (push (cons 'mode (format "%s" major-mode)) res)
        (push (cons 'text (buffer-substring-no-properties (point-min) (point-max))) res)
        (push (cons 'positions (vconcat (mapcar #'gl-p positions))) res)
        (message "%s: %d positions, %d lines" f (length positions) nlines)
        ;; --- motions -------------------------------------------------------
        (dolist (spec `((word_fwd . ,(lambda () (gl-cmd 'forward-word)))
                        (word_bwd . ,(lambda () (gl-cmd 'backward-word)))
                        (sexp_syn_fwd . ,(lambda () (gl-cmd 'adh-forward-sexp)))
                        (sexp_syn_bwd . ,(lambda () (gl-cmd 'adh-backward-sexp)))
                        (sexp_mode_fwd . ,(lambda () (gl-mode-sexp 1)))
                        (sexp_mode_bwd . ,(lambda () (gl-mode-sexp -1)))
                        (up_list . ,(lambda () (gl-cmd 'backward-up-list)))
                        (down_list . ,(lambda () (gl-cmd 'adh-down-list)))
                        (bod . ,(lambda () (gl-cmd 'beginning-of-defun)))
                        (eod . ,(lambda () (gl-cmd 'end-of-defun)))
                        (mark_defun . ,(lambda () (setq this-command 'mark-defun)
                                         (call-interactively 'mark-defun) (gl-region)))
                        (para_fwd . ,(lambda () (gl-cmd 'forward-paragraph)))
                        (para_bwd . ,(lambda () (gl-cmd 'backward-paragraph)))
                        (mark_para . ,(lambda () (setq this-command 'mark-paragraph)
                                        (call-interactively 'mark-paragraph) (gl-region)))))
          (let ((fn (cdr spec)))
            (push (cons (car spec)
                        (vconcat (mapcar (lambda (p) (gl-at p (funcall fn))) positions)))
                  res)))
        ;; --- line-oriented edits (each undone) ---------------------------------
        (let (cl cl2 rt jp jn ob oa t0 tb tb2 ret ci)
          (dolist (i lines)
            ;; comment-line on line i (point at bol+2 or eol)
            (push (gl-modify
                   (gl-goto-line i) (end-of-line)
                   (setq this-command 'comment-line last-command nil)
                   (deactivate-mark)
                   (call-interactively 'comment-line)
                   (let ((pt-line (1- (line-number-at-pos))) (pt-col (current-column)))
                     (gl-goto-line i)
                     (vector (gl-line-text) pt-line pt-col)))
                  cl)
            ;; comment-line twice: round trip?
            (push (gl-modify
                   (let ((orig (buffer-substring-no-properties (point-min) (point-max))))
                     (gl-goto-line i) (end-of-line)
                     (setq this-command 'comment-line last-command nil)
                     (call-interactively 'comment-line)
                     (gl-goto-line i) (end-of-line)
                     (setq this-command 'comment-line last-command nil)
                     (call-interactively 'comment-line)
                     (if (equal orig (buffer-substring-no-properties (point-min) (point-max)))
                         t
                       (progn (gl-goto-line i) (gl-line-text)))))
                  rt)
            ;; comment-line with an active region over lines i..i+2
            (push (if (< (+ i 2) nlines)
                      (gl-modify
                       (gl-goto-line i) (forward-char (min 1 (- (line-end-position) (point))))
                       (push-mark (point) t t)
                       (gl-goto-line (+ i 2)) (end-of-line)
                       (setq this-command 'comment-line last-command nil)
                       (call-interactively 'comment-line)
                       (gl-goto-line i)
                       (vector (gl-line-text 1) (gl-line-text 2) (gl-line-text 3)))
                    nil)
                  cl2)
            ;; H = join-line (delete-indentation) on line i
            (push (if (> i 0)
                      (gl-modify (gl-goto-line i) (end-of-line)
                                 (setq this-command 'join-line)
                                 (call-interactively 'join-line)
                                 (vector (gl-line-text) (current-column)))
                    nil)
                  jp)
            ;; I = adh-join-line-above (join following line)
            (push (if (< (1+ i) nlines)
                      (gl-modify (gl-goto-line i) (back-to-indentation)
                                 (setq this-command 'adh-join-line-above)
                                 (call-interactively 'adh-join-line-above)
                                 (vector (gl-line-text) (current-column)))
                    nil)
                  jn)
            ;; A = adh-insert-line-below
            (push (gl-modify (gl-goto-line i) (back-to-indentation)
                             (setq this-command 'adh-insert-line-below)
                             (call-interactively 'adh-insert-line-below)
                             (vector (gl-line-text) (current-column)))
                  ob)
            ;; E = adh-insert-line-above
            (push (gl-modify (gl-goto-line i) (back-to-indentation)
                             (setq this-command 'adh-insert-line-above)
                             (call-interactively 'adh-insert-line-above)
                             (vector (gl-line-text) (current-column)))
                  oa)
            ;; TAB from indentation 0
            (push (gl-modify (gl-goto-line i) (gl-set-indentation "")
                             (back-to-indentation)
                             (setq this-command 'indent-for-tab-command last-command nil)
                             (call-interactively 'indent-for-tab-command)
                             (gl-indent-string))
                  t0)
            ;; TAB from a wrong indentation (13 spaces)
            (push (gl-modify (gl-goto-line i) (gl-set-indentation (make-string 13 ?\s))
                             (back-to-indentation)
                             (setq this-command 'indent-for-tab-command last-command nil)
                             (call-interactively 'indent-for-tab-command)
                             (gl-indent-string))
                  tb)
            ;; TAB twice on the original line (python cycling)
            (push (gl-modify (gl-goto-line i) (back-to-indentation)
                             (setq this-command 'indent-for-tab-command last-command nil)
                             (call-interactively 'indent-for-tab-command)
                             (let ((first (gl-indent-string)))
                               (setq last-command 'indent-for-tab-command
                                     this-command 'indent-for-tab-command)
                               (call-interactively 'indent-for-tab-command)
                               (vector first (gl-indent-string))))
                  tb2)
            ;; RET at end of line i (electric indent)
            (push (gl-modify (gl-goto-line i) (end-of-line)
                             (setq this-command 'newline last-command nil)
                             (call-interactively 'newline)
                             (vector (save-excursion (forward-line -1) (gl-line-text))
                                     (gl-line-text) (current-column)))
                  ret)
            ;; indent-according-to-mode on the original line
            (push (gl-modify (gl-goto-line i)
                             (let ((r (indent-according-to-mode)))
                               (vector (gl-indent-string) (format "%s" r))))
                  ci))
          (push (cons 'comment_line (vconcat (nreverse cl))) res)
          (push (cons 'comment_line_roundtrip (vconcat (nreverse rt))) res)
          (push (cons 'comment_region3 (vconcat (nreverse cl2))) res)
          (push (cons 'join_prev (vconcat (nreverse jp))) res)
          (push (cons 'join_next (vconcat (nreverse jn))) res)
          (push (cons 'open_below (vconcat (nreverse ob))) res)
          (push (cons 'open_above (vconcat (nreverse oa))) res)
          (push (cons 'tab_from0 (vconcat (nreverse t0))) res)
          (push (cons 'tab_from13 (vconcat (nreverse tb))) res)
          (push (cons 'tab_twice (vconcat (nreverse tb2))) res)
          (push (cons 'ret_eol (vconcat (nreverse ret))) res)
          (push (cons 'indent_line (vconcat (nreverse ci))) res))
        ;; --- whole-buffer indentation ----------------------------------------
        (push (cons 'indent_region_orig
                    (gl-modify (indent-region (point-min) (point-max))
                               (buffer-substring-no-properties (point-min) (point-max))))
              res)
        (push (cons 'indent_region_stripped
                    (gl-modify (gl-strip-all)
                               (indent-region (point-min) (point-max))
                               (buffer-substring-no-properties (point-min) (point-max))))
              res))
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
        (gl-file (expand-file-name f) outdir)
      (error (message "FAILED %s: %S" f err)))))
 (setq command-line-args-left nil))
