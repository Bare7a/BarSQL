-- Schema compare's other side, in the demo video and screenshot 18: the same forum a release behind.
CREATE SCHEMA staging;
CREATE TABLE staging.categories (LIKE public.categories INCLUDING ALL);
CREATE TABLE staging.users (LIKE public.users INCLUDING ALL);
ALTER TABLE staging.users DROP COLUMN preferences, DROP COLUMN tags, ALTER COLUMN display_name SET NOT NULL;
CREATE TABLE staging.posts (LIKE public.posts INCLUDING ALL);
ALTER TABLE staging.posts DROP COLUMN metadata, ALTER COLUMN title TYPE character varying(120);
-- A table the newer release dropped.
CREATE TABLE staging.post_drafts (
    id bigint PRIMARY KEY,
    post_id bigint,
    body text,
    saved_at timestamp without time zone DEFAULT now()
);

-- A trigger for the tour to open in the schema tree.
CREATE FUNCTION public.normalize_email() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.email := lower(NEW.email);
    RETURN NEW;
END;
$$;
CREATE TRIGGER users_normalize_email BEFORE INSERT OR UPDATE OF email ON public.users
    FOR EACH ROW EXECUTE FUNCTION public.normalize_email();
