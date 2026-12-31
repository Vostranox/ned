-- sample.sql
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
SELECT u.name, COUNT(*) AS n
FROM users AS u
WHERE u.id > 10 AND u.name LIKE 'a%'
GROUP BY u.name;
