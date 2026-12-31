;;; sample.el --- indentation corpus  -*- lexical-binding: t -*-

;;; Commentary:
;; Forms every Emacs Lisp file uses, flattened; batch Emacs indents them.

;;; Code:

(require 'cl-lib)

(defvar ned-sample-alist
  '((one . 1)
    (two . 2))
  "An alist.")

(defun ned-sample-sum (list &optional start)
  "Sum LIST from START."
  (let ((total (or start 0))
        (rest list))
    (while rest
      (setq total (+ total (car rest))
            rest (cdr rest)))
    total))

(defun ned-sample-classify (x)
  (cond ((null x) 'none)
        ((numberp x)
         (if (> x 0)
             'positive
           'negative))
        (t
         (condition-case err
             (symbol-name x)
           (error (message "%s" err)
                  nil)))))

(defmacro ned-sample-with-buffer (name &rest body)
  (declare (indent 1))
  `(with-current-buffer (get-buffer-create ,name)
     ,@body))

(ned-sample-with-buffer "*x*"
                        (insert "a")
                        (insert "b"))

(when (featurep 'cl-lib)
  (cl-loop for i from 0 below 3
           collect i))

(cl-flet ((double (x)
            (* 2 x)))
  (double 21))

(let* ((a 1)
       (b (+ a
             2)))
  (list a
        b
        :key 'value
        :other 'value))

(save-excursion
  (goto-char (point-min))
  (forward-line 1))

(progn
  (message "one")
  (message "two"))

(unwind-protect
    (ignore)
  (message "done"))

(mapcar (lambda (x)
          (1+ x))
        '(1 2 3))

(dolist (item '(a b c))
  (pcase item
    ('a (message "a"))
    (_ (message "other"))))

(setq ned-sample-var
      (list 1 2
            3 4))

(defun ned-sample-long-arguments (first second
                                        third)
  (funcall #'ignore first second third))

(if (> 1 2)
    (message "never")
  (message "else")
  (message "and more"))

(with-temp-buffer
  (insert "text")
  (buffer-string))

(let ((s "a string
that spans lines"))
  (message s))

(add-hook 'after-init-hook
          (lambda ()
            (message "ready")))

(defcustom ned-sample-option nil
  "An option."
  :type 'boolean
  :group 'ned)

[1 2
   3]

;; A comment at code level.
(defconst ned-sample-constant 42
  "Doc.")
                                        ; A lone semicolon comment.

(provide 'ned-sample)
;;; sample.el ends here
