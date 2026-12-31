-- LOCAL DIVERGENCE (sumit-m/buzz): who may create channels, groups and
-- repositories in a community, set with kind:9039. NULL follows the relay's
-- BUZZ_CHANNEL_CREATION.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE communities
    ADD COLUMN channel_creation TEXT
        CHECK (channel_creation IN ('members', 'maintainers'));
