;;;; sample.lisp
(defpackage :sample (:use :cl))
(in-package :sample)
(defun greet (name &key (loud nil))
  "Greet NAME."
  (let ((greeting (format nil "Hello, ~a" name)))
    (if loud (string-upcase greeting) greeting)))
(defclass point () ((x :initarg :x :accessor point-x)))
