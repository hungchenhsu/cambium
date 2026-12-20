-- ADR-0026: each generation records the backend instance that holds it.
-- Existing deployments have one instance, named default. A name has 1 to 63
-- lowercase ASCII letters, digits and '-', and starts with a letter or digit.
-- EXECUTE PROCEDURE keeps PostgreSQL 10 support.
ALTER TABLE generations ADD COLUMN instance TEXT COLLATE "C" NOT NULL DEFAULT 'default'
    CHECK (instance ~ '^[a-z0-9][a-z0-9-]{0,62}$');
CREATE FUNCTION generation_instance_is_fixed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.instance IS DISTINCT FROM OLD.instance THEN
        RAISE EXCEPTION 'a generation keeps its instance';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER generation_instance_is_fixed BEFORE UPDATE OF instance ON generations
    FOR EACH ROW EXECUTE PROCEDURE generation_instance_is_fixed();
