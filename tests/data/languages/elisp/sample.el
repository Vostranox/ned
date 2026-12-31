;;; sample.el --- a sample  -*- lexical-binding: t -*-
(defvar ned-sample-count 0 "How many.")
(defun ned-sample (name &optional loud)
  "Greet NAME, LOUD if asked."
  (let ((greeting (format "Hello, %s" name)))
    (when loud
      (setq greeting (upcase greeting)))
    (message "%s" greeting)))
