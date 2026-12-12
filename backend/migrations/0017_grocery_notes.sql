-- Optional free-text note on a shopping-list item (feedback #15), e.g.
-- "the soft one". Empty string = no note; the UI hides it entirely.
ALTER TABLE grocery_items ADD COLUMN note TEXT NOT NULL DEFAULT '';
