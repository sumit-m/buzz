-- LOCAL DIVERGENCE (sumit-m/buzz): the community role `guest`, below member.
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '5s';

ALTER TABLE relay_members
    DROP CONSTRAINT relay_members_role_check,
    ADD CONSTRAINT relay_members_role_check
        CHECK (role IN ('owner', 'admin', 'member', 'guest'));

ALTER TABLE relay_invites
    DROP CONSTRAINT relay_invites_role_check,
    ADD CONSTRAINT relay_invites_role_check
        CHECK (role IN ('member', 'guest'));
