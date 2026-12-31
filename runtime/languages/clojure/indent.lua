-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from clojure-mode's `define-clojure-indent` table: Clojure indentation in that mode's default
-- `always-align` style. A number counts the form's special arguments (indented four columns). "defn"
-- marks a body after the first line. A list is the form's own spec followed by those of the lists among
-- its arguments (the last one repeating), as clojure-mode reads `(2 nil nil (:defn))`. Without a spec,
-- `def…` (except `default…`) and `with-…` symbols indent as `defn`.

return {
  style = "clojure",
  forms = {
    -- Built-ins.
    ["ns"] = 1,
    ["fn"] = "defn",
    ["def"] = "defn",
    ["defn"] = "defn",
    ["bound-fn"] = "defn",
    ["if"] = 1,
    ["if-not"] = 1,
    ["case"] = 1,
    ["cond"] = 0,
    ["condp"] = 2,
    ["cond->"] = 1,
    ["cond->>"] = 1,
    ["when"] = 1,
    ["while"] = 1,
    ["when-not"] = 1,
    ["when-first"] = 1,
    ["do"] = 0,
    ["delay"] = 0,
    ["future"] = 0,
    ["comment"] = 0,
    ["doto"] = 1,
    ["locking"] = 1,
    ["proxy"] = { 2, "nil", "nil", { "defn" } },
    ["as->"] = 2,
    ["fdef"] = 1,
    ["reify"] = { "defn", { 1 } },
    ["deftype"] = { 2, "nil", "nil", { "defn" } },
    ["defrecord"] = { 2, "nil", "nil", { "defn" } },
    ["defprotocol"] = { 1, { "defn" } },
    ["definterface"] = { 1, { "defn" } },
    ["extend"] = 1,
    ["extend-protocol"] = { 1, "defn" },
    ["extend-type"] = { 1, "defn" },
    ["specify"] = { 1, "defn" },
    ["specify!"] = { 1, "defn" },
    ["try"] = 0,
    ["catch"] = 2,
    ["finally"] = 0,
    -- Binding forms.
    ["let"] = 1,
    ["letfn"] = { 1, { { "defn" } }, "nil" },
    ["binding"] = 1,
    ["loop"] = 1,
    ["for"] = 1,
    ["doseq"] = 1,
    ["dotimes"] = 1,
    ["when-let"] = 1,
    ["if-let"] = 1,
    ["when-some"] = 1,
    ["if-some"] = 1,
    ["this-as"] = 1,
    ["defmethod"] = "defn",
    -- clojure.test.
    ["testing"] = 1,
    ["deftest"] = "defn",
    ["are"] = 2,
    ["use-fixtures"] = "defn",
    -- core.logic.
    ["run"] = "defn",
    ["run*"] = "defn",
    ["fresh"] = "defn",
    -- core.async.
    ["alt!"] = 0,
    ["alt!!"] = 0,
    ["go"] = 0,
    ["go-loop"] = 1,
    ["thread"] = 0,
  },
}
