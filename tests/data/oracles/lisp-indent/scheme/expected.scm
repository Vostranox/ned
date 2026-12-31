;;; sample.scm --- indentation corpus

(define (square x)
  (* x x))

(define (fact n)
  (if (= n 0)
      1
      (* n (fact (- n 1)))))

(define-record-type point
  (make-point x y)
  point?
  (x point-x)
  (y point-y))

(let ((a 1)
      (b 2))
  (+ a b))

(let loop ((i 0))
  (when (< i 3)
    (display i)
    (loop (+ i 1))))

(let* ((x 1)
       (y (+ x 1)))
  (list x y))

(letrec ((even? (lambda (n)
                  (if (= n 0) #t (odd? (- n 1)))))
         (odd? (lambda (n)
                 (if (= n 0) #f (even? (- n 1))))))
  (even? 10))

(cond ((> 1 2) 'greater)
      ((< 1 2) 'less)
      (else 'equal))

(case (car '(c d))
  ((a e i o u) 'vowel)
  ((w y) 'semivowel)
  (else 'consonant))

(lambda (x)
  (+ x 1))

(do ((vec (make-vector 5))
     (i 0 (+ i 1)))
    ((= i 5) vec)
  (vector-set! vec i i))

(define-syntax swap!
  (syntax-rules ()
    ((_ a b)
     (let ((tmp a))
       (set! a b)
       (set! b tmp)))))

(call-with-output-file "out.txt"
  (lambda (port)
    (display "hi" port)))

(map (lambda (x)
       (* x x))
     '(1 2 3))

(begin
  (display "one")
  (newline))

(define-values (q r)
  (floor/ 7 2))

(guard (e (#t (display "error")))
  (raise 'boom))

(parameterize ((current-output-port (current-error-port)))
  (display "to stderr"))

(defmacro-like thing
  body)

#| A block
comment |#

(vector-map
 (lambda (x) x)
 #(1 2 3))
