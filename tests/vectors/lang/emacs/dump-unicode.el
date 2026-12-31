;;; -*- lexical-binding: t -*-
(load (expand-file-name "elisp/dump-modes.el" default-directory) nil t)
;; Run-length encode the standard syntax table over U+0080..U+10FFFF (BMP + SMP).
(let ((tbl (standard-syntax-table)) (prev nil) (start #x80) (out nil))
  (cl-loop for c from #x80 to #x10FFFF do
           (let ((d (ll-syntax-desc (aref tbl c))))
             (unless (equal d prev)
               (when prev (push (vector start (1- c) prev) out))
               (setq prev d start c))))
  (push (vector start #x10FFFF prev) out)
  (with-temp-file (expand-file-name "out/unicode-syntax.json" default-directory)
    (insert (json-encode (vconcat (nreverse out))))))
;; script table boundaries (char-script-table) for word_boundary_p, BMP only
(let ((prev nil) (start 0) (out nil))
  (cl-loop for c from 0 to #x2FFFF do
           (let ((s (aref char-script-table c)))
             (unless (eq s prev)
               (when (or prev (> c 0)) (push (vector start (1- c) (format "%s" prev)) out))
               (setq prev s start c))))
  (push (vector start #x2FFFF (format "%s" prev)) out)
  (with-temp-file (expand-file-name "out/unicode-script.json" default-directory)
    (insert (json-encode (vconcat (nreverse out))))))
(message "word-combining-categories=%S word-separating-categories=%S" word-combining-categories word-separating-categories)
(message "find-word-boundary-function-table nonnil? %S" (let (r) (map-char-table (lambda (k v) (when v (push k r))) find-word-boundary-function-table) r))
