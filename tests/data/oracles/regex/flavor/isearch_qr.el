;;; isearch_qr.el --- ground truth for isearch lax whitespace / smart case and query-replace case rules -*- lexical-binding: t -*-
(require 'cl-lib)
(defconst text "Foo foo FOO fOO foo_bar foobar\n(defun buffer-name ()\n  (let ((buf (current-buffer)))\n    buf))\nmake-string make_string MAKE STRING\nfoo  x  bar | foo\nbar\n")
(defun spans-lax (s)
  "Matches of isearch string S as isearch does it: literal, lax whitespace .*?, smart case."
  (with-temp-buffer
    (insert text) (goto-char (point-min))
    (let ((case-fold-search (isearch-no-upper-case-p s nil))
          (search-spaces-regexp ".*?") res)
      (while (re-search-forward (regexp-quote s) nil t)
        (push (format "%d-%d" (1- (match-beginning 0)) (1- (match-end 0))) res)
        (when (= (match-beginning 0) (match-end 0)) (forward-char 1)))
      (mapconcat #'identity (nreverse res) ","))))
(defun qr (from to &optional regexp)
  "Result of replacing FROM by TO everywhere with case-fold-search/case-replace t (query-replace rules)."
  (with-temp-buffer
    (insert text) (goto-char (point-min))
    (let ((case-fold-search t) (case-replace t) (search-upper-case t))
      (perform-replace from to nil regexp nil))
    (buffer-string)))
(with-temp-file (expand-file-name "isearch_qr.txt" (file-name-directory load-file-name))
  (dolist (s '("foo" "Foo" "foo bar" "defun buffer" "make string" "(let ((" "foo  x" "FOO" " x"))
    (insert (format "LAX\t%s\t%s\n" s (spans-lax s))))
  (dolist (c '(("foo" "bar") ("foo" "Bar") ("make-string" "build-text") ("buf" "b") ("FOO" "bar")
               ("\\(foo\\)\\(_?bar\\)" "\\2-\\1" t) ("foo" "x\\&y" t) ("fo+" "word" t)))
    (insert (format "QR\t%S\t%S\t%S\t%S\n" (nth 2 c) (car c) (cadr c)
                    (qr (car c) (cadr c) (nth 2 c))))))
