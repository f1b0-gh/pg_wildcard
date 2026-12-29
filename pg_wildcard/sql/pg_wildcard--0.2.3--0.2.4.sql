-- SPDX-License-Identifier: Apache-2.0
-- Included by both the new-install script and the 0.2.3 upgrade.
CREATE FUNCTION wc_backend_enabled(name text) RETURNS boolean STRICT IMMUTABLE PARALLEL SAFE
LANGUAGE c AS 'MODULE_PATHNAME', 'wc_backend_enabled_wrapper';

DO $install$
DECLARE
    has_antalya_fdw boolean;
BEGIN
    has_antalya_fdw := EXISTS (
        SELECT 1 FROM pg_catalog.pg_foreign_data_wrapper w
        JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_foreign_data_wrapper'::regclass
             AND d.objid = w.oid AND d.deptype = 'e'
        JOIN pg_catalog.pg_extension e ON e.oid = d.refobjid
        WHERE w.fdwname = 'wildcard_fdw' AND e.extname = 'pg_wildcard'
    );
    IF NOT wc_backend_enabled('antalya') AND has_antalya_fdw THEN
        RAISE EXCEPTION 'upgrading this catalog requires a pg_wildcard library built with antalya';
    END IF;
    IF wc_backend_enabled('antalya') THEN
        CREATE FUNCTION wildcard_fdw_validator(text[], oid) RETURNS void STRICT
        LANGUAGE c AS 'MODULE_PATHNAME', 'wildcard_fdw_validator_wrapper';
        IF has_antalya_fdw THEN
            ALTER FOREIGN DATA WRAPPER wildcard_fdw VALIDATOR wildcard_fdw_validator;
        ELSE
            CREATE FUNCTION wildcard_fdw_handler() RETURNS fdw_handler STRICT
            LANGUAGE c AS 'MODULE_PATHNAME', 'wildcard_fdw_handler_wrapper';
            CREATE FOREIGN DATA WRAPPER wildcard_fdw HANDLER wildcard_fdw_handler
                VALIDATOR wildcard_fdw_validator;
        END IF;
    END IF;
    IF NOT wc_backend_enabled('quickwit') THEN
        RETURN;
    END IF;
    CREATE SCHEMA wildcard_qw;
    GRANT USAGE ON SCHEMA wildcard_qw TO PUBLIC;
    CREATE TABLE wildcard_qw.original (
        generation text NOT NULL,
        occurrence_id bigint NOT NULL,
        message text NOT NULL CHECK(octet_length(message) <= 65536),
        covered boolean NOT NULL DEFAULT false,
        PRIMARY KEY (generation, occurrence_id)
    );
    PERFORM pg_catalog.pg_extension_config_dump('wildcard_qw.original', '');
    CREATE INDEX ON wildcard_qw.original(generation,occurrence_id) WHERE NOT covered;
    CREATE TABLE wildcard_qw.manifest (
        generation text PRIMARY KEY, binding text NOT NULL, binding_digest bytea NOT NULL
    );
    CREATE FUNCTION wildcard_qw.digest_manifest() RETURNS trigger
    LANGUAGE plpgsql SET search_path = pg_catalog AS $$
    BEGIN
        NEW.binding_digest := sha256(convert_to(NEW.binding,'UTF8'));
        RETURN NEW;
    END $$;
    CREATE TRIGGER digest_manifest BEFORE INSERT OR UPDATE OF binding,binding_digest
    ON wildcard_qw.manifest FOR EACH ROW EXECUTE FUNCTION wildcard_qw.digest_manifest();
    CREATE FUNCTION wildcard_qw.mark_uncovered() RETURNS trigger
    LANGUAGE plpgsql SET search_path = pg_catalog AS $$
    BEGIN
        NEW.covered := false;
        RETURN NEW;
    END $$;
    CREATE TRIGGER mark_uncovered BEFORE INSERT OR UPDATE OF generation,occurrence_id,message
    ON wildcard_qw.original FOR EACH ROW EXECUTE FUNCTION wildcard_qw.mark_uncovered();
    CREATE FUNCTION wc_quickwit_seal(target oid) RETURNS bigint STRICT VOLATILE PARALLEL UNSAFE
    LANGUAGE c AS 'MODULE_PATHNAME', 'wc_quickwit_seal_wrapper';
    REVOKE ALL ON FUNCTION wc_quickwit_seal(oid) FROM PUBLIC;
    CREATE FUNCTION quickwit_fdw_handler() RETURNS fdw_handler STRICT
    LANGUAGE c AS 'MODULE_PATHNAME', 'quickwit_fdw_handler_wrapper';
    CREATE FUNCTION quickwit_fdw_validator(text[], oid) RETURNS void STRICT
    LANGUAGE c AS 'MODULE_PATHNAME', 'quickwit_fdw_validator_wrapper';
    CREATE FOREIGN DATA WRAPPER quickwit_fdw HANDLER quickwit_fdw_handler
        VALIDATOR quickwit_fdw_validator;
END
$install$;
