;;; emacs_spans.el --- all match spans (char offsets) of Emacs regexps, standard syntax table -*- lexical-binding: t -*-
(require (quote cl-lib))
(require 'json)
(let* ((dir (file-name-directory load-file-name))
       (cases (with-temp-buffer (insert-file-contents (expand-file-name "emacs_cases.json" dir))
                                (json-parse-buffer :array-type 'list)))
       (pats (gethash "pats" cases)) (hays (gethash "hays" cases)))
  (with-temp-file (expand-file-name "emacs_spans.txt" dir)
    (let ((buf (current-buffer)))
      (with-temp-buffer
        (set-syntax-table (standard-syntax-table))
        (cl-loop for p in pats for pi from 0 do
          (cl-loop for h in hays for hi from 0 do
            (let ((case-fold-search nil) (pos 0) (spans nil) (err nil))
              (condition-case e
                  (while (and (<= pos (length h)) (string-match p h pos))
                    (push (format "%d-%d" (match-beginning 0) (match-end 0)) spans)
                    (setq pos (if (= (match-end 0) (match-beginning 0)) (1+ (match-end 0)) (match-end 0))))
                (error (setq err (format "ERR %S" (cadr e)))))
              (with-current-buffer buf
                (insert (format "%d\t%d\t%s\n" pi hi (or err (mapconcat #'identity (nreverse spans) ","))))))))))))
