;;; surround.el --- surround vectors from batch Emacs at ee91d77 -*- lexical-binding: t -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; With a single cursor, `m s` (adh-match-surround) with no
;; region and with forward and backward regions, and `m r`/`m d` (adh-match-replace-surround,
;; adh-match-delete-surround) with OLD in the pair set, `m` and `*`, counts 1 and 2, with no region and
;; with regions inside and across pairs.  For each case: the text after, point, mark, whether the region
;; is active, and whether one undo restores the text; or the error.
;;
;; Usage: HOME=$S/home ADH_COPY=$S/emacsd emacs --batch -l load.el -l surround.el OUT.json
;; Positions are 0-based.
(require 'json)
(require 'cl-lib)
(transient-mark-mode 1)

(defun sv-p (pos) (and pos (1- pos)))

(defun sv-case (text point mark command args)
  "Run COMMAND with ARGS on TEXT with point at POINT and, if MARK, an active region to MARK."
  (with-temp-buffer
    (fundamental-mode)
    (insert text)
    (buffer-enable-undo)
    (undo-boundary)
    (goto-char (1+ point))
    (deactivate-mark)
    (set-marker (mark-marker) nil)
    (when mark
      (push-mark (1+ mark) t t)
      (goto-char (1+ point)))
    (setq last-command nil adh--match-last-selection nil)
    (let ((result
           (condition-case err
               (progn
                 (apply command args)
                 (undo-boundary)
                 (let ((after (buffer-string))
                       (pt (sv-p (point)))
                       (mk (sv-p (mark t)))
                       (active (and mark-active t)))
                   (let ((restored (condition-case nil
                                       (progn (primitive-undo 1 (cdr buffer-undo-list))
                                              (equal (buffer-string) text))
                                     (error nil))))
                     `((text . ,after) (point . ,pt) (mark . ,mk) (active . ,(if active t :json-false))
                       (undone . ,(if restored t :json-false))))))
             (error `((error . ,(error-message-string err)))))))
      `((input . ,text) (point . ,point) (mark . ,mark)
        (command . ,(symbol-name command))
        (args . ,(vconcat (mapcar (lambda (a) (if (and (characterp a) (> a 31)) (char-to-string a) a)) args)))
        (result . ,result)))))

(defun sv-all ()
  (let (cases)
    ;; m s: no region, a forward region, a backward region.
    (dolist (c '(?\( ?\) ?\[ ?\{ ?< ?\" ?' ?` ?*))
      (dolist (setup '((1 nil) (3 1) (1 3)))
        (push (sv-case "abc def ghi" (nth 0 setup) (nth 1 setup) #'adh-match-surround (list c)) cases)))
    ;; m r and m d: OLD in the pair set, m and *, counts 1 and 2, with no region and regions.
    (dolist (sample '(("(a (b c) d) [x {y} z] \"q (r) s\" `t` *u* 'v' <w>"
                       ;; no region, at b; inside (b c); across the inner pair to d; in the string; on x
                       (5 nil) (5 7) (6 10) (26 nil) (13 nil) (37 nil) (41 nil) (45 nil))
                      ("f<T>(a -> b) and \"m (n) o\" *p q*"
                       (2 nil) (8 nil) (21 nil) (29 nil))))
      (let ((text (car sample)))
        (dolist (setup (cdr sample))
          (dolist (old '(?\( ?\[ ?\{ ?< ?\" ?' ?` ?m ?*))
            (dolist (count '(1 2))
              (push (sv-case text (nth 0 setup) (nth 1 setup)
                             #'adh-match-replace-surround (list old ?\[ count))
                    cases)
              (push (sv-case text (nth 0 setup) (nth 1 setup)
                             #'adh-match-delete-surround (list old count))
                    cases))))))
    (nreverse cases)))

(when command-line-args-left
  (let ((out (car command-line-args-left)))
    (with-temp-file out
      (let ((json-encoding-pretty-print nil))
        (insert (json-encode (vconcat (sv-all))))))
    (message "wrote %s" out))
  (setq command-line-args-left nil))
