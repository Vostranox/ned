;;; dump-charfold.el --- dump Emacs' char-fold equivalences (read-only)  -*- lexical-binding: t -*-
;; Writes table.txt next to this file. Each line is one entry of `char-fold-table' as built by
;; `char-fold--make-table' with `char-fold--no-regexp' bound, so the variants stay lists:
;;   T <char> <variant> <variant> ...   a character and the strings it matches besides itself
;;   M <char> <suffix> <variant>        a ligature: <char> followed by <suffix> also matches <variant>
;; Characters are written as hexadecimal code points; a string as its code points joined by `+'.
(require 'char-fold)
(defun dump-charfold--hex (s)
  (mapconcat (lambda (c) (format "%x" c)) (string-to-list s) "+"))
(let* ((dir (file-name-directory load-file-name))
       (table (let ((char-fold--no-regexp t)) (char-fold--make-table)))
       (multi (char-table-extra-slot table 0))
       (lines nil))
  (map-char-table
   (lambda (char variants)
     (when (and variants (listp variants))
       (dolist (c (if (consp char) (number-sequence (car char) (cdr char)) (list char)))
         (push (format "T %x %s" c (mapconcat #'dump-charfold--hex variants " ")) lines))))
   table)
  (map-char-table
   (lambda (char alist)
     (dolist (c (if (consp char) (number-sequence (car char) (cdr char)) (list char)))
       (dolist (entry alist)
         (let ((variant (cdr entry)))
           ;; The variant is `regexp-quote'd: drop the backslash of a quoted special character.
           (when (and (= (length variant) 2) (eq (aref variant 0) ?\\))
             (setq variant (substring variant 1)))
           (push (format "M %x %s %s" c (dump-charfold--hex (car entry)) (dump-charfold--hex variant))
                 lines)))))
   multi)
  (with-temp-file (expand-file-name "table.txt" dir)
    (insert (mapconcat #'identity (sort lines #'string<) "\n") "\n")))
