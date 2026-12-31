# sample.janet
(defn greet
  "Greet NAME."
  [name]
  (string "Hello, " name))
(each n ["a" "b"]
  (print (greet n)))
