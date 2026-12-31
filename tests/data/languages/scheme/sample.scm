;;; sample.scm
(define (greet name)
  "Greet NAME."
  (string-append "Hello, " name))
(let loop ((i 0))
  (when (< i 3)
    (display (greet "you"))
    (loop (+ i 1))))
