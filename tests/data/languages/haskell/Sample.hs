-- Sample.hs
module Sample (greet) where

import Data.Char (toUpper)

-- | Greet someone.
greet :: String -> Bool -> String
greet name loud = if loud then map toUpper g else g
  where g = "Hello, " ++ name
