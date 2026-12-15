-- Smart Client Directory (دليل العملاء الذكي): main schema.
-- Rules enforced by the database itself:
--   * No table allows DELETE (triggers are created at startup by src/db.rs for every table).
--   * memos and change_log are append-only (no UPDATE either).
--   * Every INSERT/UPDATE on a business table writes a change_log row (triggers created at startup).
-- Dates are UTC text: 'YYYY-MM-DD HH:MM:SS' (datetime('now')) or 'YYYY-MM-DD' (date('now')).

PRAGMA foreign_keys = ON;

-- Who is writing right now. The server sets this row inside every write transaction and clears
-- it before commit, so change_log triggers know the actor and the source. A write made outside
-- the server (for example the sqlite3 tool) is logged with actor NULL and source 'external'.
CREATE TABLE IF NOT EXISTS write_context (
    id       INTEGER PRIMARY KEY CHECK (id = 1),
    actor_id INTEGER,
    source   TEXT
);
INSERT OR IGNORE INTO write_context (id) VALUES (1);

CREATE TABLE IF NOT EXISTS users (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    mobile     TEXT,
    email      TEXT,  -- the sign-in name (lower case, see text::email); added to older databases by src/db.rs
    role       TEXT NOT NULL DEFAULT 'user'
               CHECK (role IN ('user', 'account_manager', 'crm', 'executive', 'admin')),
    sector_id  INTEGER REFERENCES sectors(id),
    status     TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
-- The email is the sign-in name, so no two users share one. The mobile is optional (WhatsApp will
-- need it later) and also unique.
CREATE UNIQUE INDEX IF NOT EXISTS users_email ON users(email) WHERE email IS NOT NULL AND email <> '';
CREATE UNIQUE INDEX IF NOT EXISTS users_mobile ON users(mobile) WHERE mobile IS NOT NULL AND mobile <> '';

-- Each user's password as an Argon2id PHC string. Kept apart from users; change_log records
-- every change of this table without the password_hash column (see HIDDEN_COLUMNS in src/db.rs).
-- must_change = 1 for a temporary password: the user must set a new one before anything else.
CREATE TABLE IF NOT EXISTS user_credentials (
    id            INTEGER PRIMARY KEY,
    user_id       INTEGER NOT NULL UNIQUE REFERENCES users(id),
    password_hash TEXT NOT NULL,
    must_change   INTEGER NOT NULL DEFAULT 1 CHECK (must_change IN (0, 1)),
    changed_at    TEXT NOT NULL DEFAULT (datetime('now')),
    changed_by    INTEGER REFERENCES users(id)
);

-- Signed-in sessions. Only the SHA-256 of the cookie token is stored. A session that ends
-- (sign-out, password reset, account disabled) is marked with ended_at, never deleted.
CREATE TABLE IF NOT EXISTS sessions (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id),
    token_hash TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL,
    ended_at   TEXT
);
CREATE INDEX IF NOT EXISTS sessions_user ON sessions(user_id);

CREATE TABLE IF NOT EXISTS sectors (
    id                 INTEGER PRIMARY KEY,
    name               TEXT NOT NULL UNIQUE,
    sort_order         INTEGER NOT NULL,
    account_manager_id INTEGER REFERENCES users(id)
);

CREATE TABLE IF NOT EXISTS entities (
    id         INTEGER PRIMARY KEY,
    sector_id  INTEGER NOT NULL REFERENCES sectors(id),
    name       TEXT NOT NULL,
    aliases    TEXT NOT NULL DEFAULT '',  -- other names, separated by comma, Arabic comma or new line
    status     TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
    created_by INTEGER REFERENCES users(id),
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS entities_sector ON entities(sector_id);

-- The administrative regions of the Kingdom (change request CR-01, 2026-12-14). A closed list:
-- an entry is matched on the name or one of its other names (aliases, separated like those of
-- entities), after normalisation.
CREATE TABLE IF NOT EXISTS regions (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    aliases    TEXT NOT NULL DEFAULT '',
    sort_order INTEGER NOT NULL
);

-- One fixed list of job titles shared by every entity. Exactly one row is the "أخرى" (other) row.
CREATE TABLE IF NOT EXISTS job_titles (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    sort_order INTEGER NOT NULL,
    is_other   INTEGER NOT NULL DEFAULT 0 CHECK (is_other IN (0, 1)),
    active     INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1))
);
CREATE UNIQUE INDEX IF NOT EXISTS job_titles_one_other ON job_titles(is_other) WHERE is_other = 1;

-- One permanent record per person. 'pending' is not used: entries that wait for approval are kept
-- in the entries table and become a person only when approved.
CREATE TABLE IF NOT EXISTS persons (
    id         INTEGER PRIMARY KEY,
    name_ar    TEXT NOT NULL DEFAULT '',
    name_en    TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('pending', 'active', 'archived')),
    created_by INTEGER REFERENCES users(id),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    CHECK (name_ar <> '' OR name_en <> '')
);

-- A person's job at an entity. A transfer closes the open row (ended_on) and opens a new one.
-- department (الإدارة) and region (المنطقة الإدارية, optional) live here because they change with
-- a transfer. region_id is added to older databases by src/db.rs.
CREATE TABLE IF NOT EXISTS positions (
    id           INTEGER PRIMARY KEY,
    person_id    INTEGER NOT NULL REFERENCES persons(id),
    entity_id    INTEGER NOT NULL REFERENCES entities(id),
    job_title_id INTEGER NOT NULL REFERENCES job_titles(id),
    title_other  TEXT NOT NULL DEFAULT '',  -- free text when the title is "أخرى"
    department   TEXT NOT NULL DEFAULT '',
    region_id    INTEGER REFERENCES regions(id),
    started_on   TEXT NOT NULL DEFAULT (date('now')),
    ended_on     TEXT,
    created_by   INTEGER REFERENCES users(id),
    created_at   TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE UNIQUE INDEX IF NOT EXISTS positions_one_open ON positions(person_id) WHERE ended_on IS NULL;
CREATE INDEX IF NOT EXISTS positions_entity ON positions(entity_id);

-- Mobile numbers and emails. An old value is closed (valid_to), never erased.
-- Mobile values are stored as digits only, Saudi numbers as 9665XXXXXXXX. Emails in lower case.
CREATE TABLE IF NOT EXISTS contacts (
    id         INTEGER PRIMARY KEY,
    person_id  INTEGER NOT NULL REFERENCES persons(id),
    kind       TEXT NOT NULL CHECK (kind IN ('mobile', 'email')),
    value      TEXT NOT NULL,
    valid_from TEXT NOT NULL DEFAULT (datetime('now')),
    valid_to   TEXT,
    created_by INTEGER REFERENCES users(id)
);
CREATE INDEX IF NOT EXISTS contacts_person ON contacts(person_id);
CREATE INDEX IF NOT EXISTS contacts_value ON contacts(kind, value) WHERE valid_to IS NULL;

-- Internal memo: append-only notes with author and time.
CREATE TABLE IF NOT EXISTS memos (
    id         INTEGER PRIMARY KEY,
    person_id  INTEGER NOT NULL REFERENCES persons(id),
    body       TEXT NOT NULL CHECK (body <> ''),
    author_id  INTEGER REFERENCES users(id),
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS memos_person ON memos(person_id);

CREATE TABLE IF NOT EXISTS transfer_requests (
    id               INTEGER PRIMARY KEY,
    person_id        INTEGER NOT NULL REFERENCES persons(id),
    from_position_id INTEGER REFERENCES positions(id),
    to_entity_id     INTEGER NOT NULL REFERENCES entities(id),
    to_job_title_id  INTEGER NOT NULL REFERENCES job_titles(id),
    to_title_other   TEXT NOT NULL DEFAULT '',
    to_department    TEXT NOT NULL DEFAULT '',
    to_region_id     INTEGER REFERENCES regions(id),  -- added to older databases by src/db.rs
    note             TEXT NOT NULL DEFAULT '',
    requested_by     INTEGER REFERENCES users(id),
    requested_at     TEXT NOT NULL DEFAULT (datetime('now')),
    status           TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected')),
    decided_by       INTEGER REFERENCES users(id),
    decided_at       TEXT,
    decision_note    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS transfer_requests_person ON transfer_requests(person_id);

-- Business-development consultants (legally conditional module: test data only for now).
-- Only consultants with a contract are recorded (business rule 5). Names are sent only to the
-- roles that may see them (crm, executive, admin); everyone else gets the count.
CREATE TABLE IF NOT EXISTS consultants (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,
    contract_ref TEXT NOT NULL DEFAULT '',
    status       TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'inactive')),
    created_at   TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS consultant_links (
    id            INTEGER PRIMARY KEY,
    consultant_id INTEGER NOT NULL REFERENCES consultants(id),
    person_id     INTEGER NOT NULL REFERENCES persons(id),
    linked_by     INTEGER REFERENCES users(id),
    linked_at     TEXT NOT NULL DEFAULT (datetime('now')),
    unlinked_at   TEXT
);
CREATE INDEX IF NOT EXISTS consultant_links_person ON consultant_links(person_id);
-- A link is ended (unlinked_at), never deleted; one open link per consultant and person.
CREATE UNIQUE INDEX IF NOT EXISTS consultant_links_open ON consultant_links(consultant_id, person_id) WHERE unlinked_at IS NULL;

-- Entries that wait for the platform admin (FR-06): rows from an Excel file (or pasted from
-- Excel) entered by someone who is not the platform admin. The row is kept as typed. Nothing
-- else is created until approval, which creates the person (and a new entity if needed) and
-- sets person_id. A rejected entry stays here with the reason.
-- A business card sent over WhatsApp (FR-05) starts as 'draft': its sender confirms it (or
-- corrects it first), which makes it 'pending', or cancels it ('cancelled'; never deleted).
-- A change to this definition is applied to older databases by db::rebuild_changed_tables.
CREATE TABLE IF NOT EXISTS entries (
    id            INTEGER PRIMARY KEY,
    source        TEXT NOT NULL CHECK (source IN ('excel', 'whatsapp')),
    line          INTEGER,  -- row number in the uploaded file, when known
    name_ar       TEXT NOT NULL DEFAULT '',
    name_en       TEXT NOT NULL DEFAULT '',
    sector        TEXT NOT NULL DEFAULT '',
    entity        TEXT NOT NULL DEFAULT '',
    department    TEXT NOT NULL DEFAULT '',
    region        TEXT NOT NULL DEFAULT '',
    title         TEXT NOT NULL DEFAULT '',
    mobile        TEXT NOT NULL DEFAULT '',
    email         TEXT NOT NULL DEFAULT '',
    note          TEXT NOT NULL DEFAULT '',
    submitted_by  INTEGER REFERENCES users(id),
    submitted_at  TEXT NOT NULL DEFAULT (datetime('now')),
    status        TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('draft', 'pending', 'approved', 'rejected', 'cancelled')),
    decided_by    INTEGER REFERENCES users(id),
    decided_at    TEXT,
    decision_note TEXT NOT NULL DEFAULT '',
    person_id     INTEGER REFERENCES persons(id)
);
CREATE INDEX IF NOT EXISTS entries_status ON entries(status);

-- WhatsApp messages (through Bevatel) the platform acted on: only messages from a registered,
-- active user reach this table; nothing is kept from any other number. One row per Bevatel
-- message id, so a message is never handled twice. The card photo is personal data: it is
-- shown only to its sender and the platform admin, and never copied to change_log
-- (HIDDEN_COLUMNS in src/db.rs).
CREATE TABLE IF NOT EXISTS whatsapp_messages (
    id              INTEGER PRIMARY KEY,
    message_id      INTEGER NOT NULL UNIQUE,  -- Bevatel (Chatwoot) message id
    conversation_id INTEGER NOT NULL,         -- Bevatel conversation number
    user_id         INTEGER NOT NULL REFERENCES users(id),
    kind            TEXT NOT NULL CHECK (kind IN ('card', 'confirm', 'cancel', 'other')),
    entry_id        INTEGER REFERENCES entries(id),
    photo           BLOB,
    photo_type      TEXT NOT NULL DEFAULT '',
    outcome         TEXT NOT NULL DEFAULT '',  -- what the platform did, in words
    received_at     TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS whatsapp_messages_entry ON whatsapp_messages(entry_id);

-- Permanent change log: who, when, which row, before and after. Append-only.
CREATE TABLE IF NOT EXISTS change_log (
    id         INTEGER PRIMARY KEY,
    at         TEXT NOT NULL DEFAULT (datetime('now')),
    actor_id   INTEGER,
    source     TEXT NOT NULL,  -- grid | excel | approval | manual | admin | transfer | consultants | account | setup | seed | external
    table_name TEXT NOT NULL,
    row_id     INTEGER NOT NULL,
    action     TEXT NOT NULL CHECK (action IN ('insert', 'update')),
    before     TEXT,           -- JSON of the row before the change (NULL for insert)
    after      TEXT NOT NULL   -- JSON of the row after the change
);
CREATE INDEX IF NOT EXISTS change_log_row ON change_log(table_name, row_id);

-- Reference data -----------------------------------------------------------------------------

-- The 15 sectors from the requirements documents. Confirmed final by the user on 2026-12-02
-- (they can still be renamed from the admin page).
INSERT OR IGNORE INTO sectors (id, name, sort_order) VALUES
    (1,  'الحكومة والخدمات العامة', 1),
    (2,  'الثقافة والإعلام والترفيه والرياضة', 2),
    (3,  'السياحة والضيافة', 3),
    (4,  'العقارات والتشييد والتطوير العمراني', 4),
    (5,  'المال والاستثمار والتأمين', 5),
    (6,  'الطاقة والتعدين', 6),
    (7,  'الصناعة والتصنيع', 7),
    (8,  'التقنية والاتصالات', 8),
    (9,  'التعليم والتدريب والبحث العلمي', 9),
    (10, 'الصحة والرعاية الاجتماعية', 10),
    (11, 'النقل والخدمات اللوجستية', 11),
    (12, 'الزراعة والبيئة والمياه', 12),
    (13, 'التجارة والتجزئة', 13),
    (14, 'الخدمات المهنية والتجارية والمساندة', 14),
    (15, 'الخدمات المجتمعية والدينية وغير الربحية', 15);

-- The 13 administrative regions, in their official order. The other names are the official
-- "منطقة ..." form, common short forms and the English names, so a file in either language matches.
INSERT OR IGNORE INTO regions (id, name, aliases, sort_order) VALUES
    (1,  'الرياض',          'منطقة الرياض، Riyadh، Riyadh Region', 1),
    (2,  'مكة المكرمة',     'منطقة مكة المكرمة، مكة، Makkah، Mecca، Makkah Region', 2),
    (3,  'المدينة المنورة', 'منطقة المدينة المنورة، المدينة، Madinah، Medina، Al Madinah', 3),
    (4,  'القصيم',          'منطقة القصيم، Qassim، Al Qassim', 4),
    (5,  'المنطقة الشرقية', 'الشرقية، Eastern Province، Eastern Region', 5),
    (6,  'عسير',            'منطقة عسير، Asir، Aseer', 6),
    (7,  'تبوك',            'منطقة تبوك، Tabuk', 7),
    (8,  'حائل',            'منطقة حائل، Hail، Ha''il', 8),
    (9,  'الحدود الشمالية', 'منطقة الحدود الشمالية، Northern Borders', 9),
    (10, 'جازان',           'منطقة جازان، جيزان، Jazan، Jizan', 10),
    (11, 'نجران',           'منطقة نجران، Najran', 11),
    (12, 'الباحة',          'منطقة الباحة، Al Baha، Baha', 12),
    (13, 'الجوف',           'منطقة الجوف، Al Jouf، Jouf', 13);

-- The "other" job title must always exist; the real 4-5 titles are added from the admin page.
INSERT OR IGNORE INTO job_titles (name, sort_order, is_other) VALUES ('أخرى', 99, 1);
