-- ADR-0026: each generation records the backend instance that holds it.
-- Existing deployments have one instance, named default. A name has 1 to 63
-- lowercase ASCII letters, digits and '-', and starts with a letter or digit.
-- The byte-length comparison refuses an embedded NUL, where length() stops.
ALTER TABLE generations ADD COLUMN instance TEXT NOT NULL DEFAULT 'default'
    CHECK (typeof(instance) = 'text'
        AND length(CAST(instance AS BLOB)) BETWEEN 1 AND 63
        AND length(CAST(instance AS BLOB)) = length(instance)
        AND instance GLOB '[a-z0-9]*'
        AND instance NOT GLOB '*[^a-z0-9-]*');
CREATE TRIGGER generation_instance_is_fixed BEFORE UPDATE OF instance ON generations
    WHEN NEW.instance IS NOT OLD.instance
    BEGIN SELECT RAISE(ABORT, 'a generation keeps its instance'); END;
