(ns sample.core
  (:require [clojure.string :as str]))

(defn greet
  "Greet NAME."
  [name & {:keys [loud]}]
  (let [greeting (str "Hello, " name)]
    (if loud (str/upper-case greeting) greeting)))
