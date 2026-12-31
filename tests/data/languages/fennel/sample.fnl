;; sample.fnl
(fn greet [name]
  "Greet NAME."
  (.. "Hello, " name))
(local names [:a :b])
(each [_ n (ipairs names)]
  (print (greet n)))
