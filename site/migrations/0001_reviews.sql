-- Reviews of p0undUI. A review is written by a visitor, waits as 'pending',
-- and is shown once the site's owner has approved it. Nothing about the
-- visitor is kept: no address, no browser, no account.
CREATE TABLE reviews (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  name        TEXT    NOT NULL,
  rating      INTEGER NOT NULL CHECK (rating BETWEEN 1 AND 5),
  body        TEXT    NOT NULL,
  status      TEXT    NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved')),
  created_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
  approved_at TEXT
);

CREATE INDEX reviews_by_status ON reviews (status, created_at DESC, id DESC);
