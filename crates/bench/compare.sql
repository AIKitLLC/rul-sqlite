SELECT COUNT(*), SUM(amount) FROM events
SELECT COUNT(*), SUM(amount) FROM events WHERE amount > 9900
SELECT COUNT(*), SUM(amount) FROM events WHERE id >= 500000 AND id < 501000
SELECT amount FROM events WHERE id = ?
SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category
