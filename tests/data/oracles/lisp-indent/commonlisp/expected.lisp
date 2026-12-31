;;;; sample.lisp --- indentation corpus

(defpackage :ned-sample
  (:use :cl)
  (:export #:sum
           #:classify))

(in-package :ned-sample)

(defparameter *table*
  (make-hash-table :test 'equal))

(defun sum (list &optional (start 0))
  "Sum LIST from START."
  (let ((total start))
    (dolist (x list total)
      (incf total x))))

(defun classify (x)
  (cond ((null x) :none)
        ((numberp x)
         (if (plusp x)
             :positive
             :negative))
        (t :other)))

(defmacro with-thing ((var thing) &body body)
  `(let ((,var ,thing))
     ,@body))

(defun loops (n)
  (loop for i from 0 below n
        when (evenp i)
        collect i))

(defun simple-loop ()
  (loop
   (print 1)
   (return)))

(flet ((double (x)
         (* 2 x))
       (triple (x)
         (* 3 x)))
  (list (double 1)
        (triple 2)))

(labels ((walk (tree)
           (if (consp tree)
               (mapcar #'walk tree)
               tree)))
  (walk '(1 (2 3))))

(handler-case (error "boom")
  (error (e)
    (format t "~a" e)))

(multiple-value-bind (q r)
    (floor 7 2)
  (list q r))

(destructuring-bind (a b &rest rest)
    (list 1 2 3)
  (list a b rest))

(case (random 3)
  (0 :zero)
  (1 :one)
  (otherwise :many))

(defstruct point
  (x 0)
  (y 0))

(defclass shape ()
  ((name :initarg :name
         :accessor name))
  (:documentation "A shape."))

(defmethod area ((s shape))
  0)

(defmethod describe-shape :around ((s shape))
  (call-next-method))

(tagbody
 start
   (print 1)
   (go end)
 end)

(unwind-protect
     (print "body")
  (print "cleanup"))

(let* ((a 1)
       (b (+ a 2)))
  (when (> b a)
    (print b)))

(lambda (x)
  (* x x))

(funcall (lambda (x y)
           (+ x y))
         1 2)

(do ((i 0 (1+ i)))
    ((>= i 3))
  (print i))

(defun lambda-list (a
                    &optional b
                      c
                    &key d)
  (list a b c d))

(format t "~a ~a~%"
        1
        2)

'(a b
  c d)

#(1 2
  3)

(with-open-file (s "file"
                   :direction :output)
  (print 1 s))

#| A block
comment |#

(define-condition oops (error)
  ((what :initarg :what))
  (:report (lambda (c s)
             (format s "~a" c))))
