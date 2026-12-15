-- Test data for the prototype. Loaded only when the server starts with --demo AND the persons
-- table is empty. Every name, number and email here is made up.

-- One test user per role. The email is the sign-in name; with --demo the server gives each of
-- them a random temporary password and prints it in the console (src/auth.rs, demo_sign_ins).
-- example.com is a domain reserved for examples, so these addresses reach nobody.
INSERT OR IGNORE INTO users (id, name, email, mobile, role) VALUES
    (1, 'مدير المنصة (تجريبي)', 'admin@example.com', '966500000901', 'admin'),
    (2, 'مستخدم تجريبي', 'user@example.com', '966500000902', 'user'),
    (3, 'فريق CRM (تجريبي)', 'crm@example.com', '966500000903', 'crm'),
    (4, 'مدير حساب (تجريبي)', 'manager@example.com', '966500000904', 'account_manager'),
    (5, 'الإدارة التنفيذية (تجريبي)', 'executive@example.com', '966500000905', 'executive');

-- The test account manager looks after two sectors (sees their incomplete entities on the home page).
UPDATE sectors SET account_manager_id = 4 WHERE id IN (1, 6);

-- Placeholder job titles until management delivers the final 4-5 titles.
INSERT OR IGNORE INTO job_titles (name, sort_order) VALUES
    ('الرئيس التنفيذي', 1),
    ('مدير تقنية المعلومات', 2),
    ('مدير المشتريات', 3),
    ('مدير المشاريع', 4);

INSERT OR IGNORE INTO entities (id, sector_id, name, aliases, created_by) VALUES
    (1, 1,  'وزارة تجريبية للخدمات', 'الوزارة التجريبية', 1),
    (2, 1,  'هيئة تجريبية للتنظيم', '', 1),
    (3, 6,  'شركة الطاقة التجريبية', 'Demo Energy Co', 1),
    (4, 8,  'شركة الاتصالات التجريبية', 'Demo Telecom', 1),
    (5, 10, 'مستشفى تجريبي', '', 1),
    (6, 9,  'جامعة تجريبية', 'Demo University', 1);

INSERT OR IGNORE INTO persons (id, name_ar, name_en, created_by) VALUES
    (1, 'أحمد التجريبي', 'Ahmed Demo', 1),
    (2, 'سارة الاختبار', 'Sara Test', 1),
    (3, 'خالد المثال', '', 1),
    (4, 'نورة النموذج', 'Noura Sample', 1),
    (5, 'فهد التجربة', '', 1);

-- Regions (CR-01): four people have one; فهد التجربة has none yet (it can be filled in the grid).
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, region_id, created_by)
SELECT 1, 1, 1, id, 'الإدارة العامة لتقنية المعلومات', 1, 1 FROM job_titles WHERE name = 'مدير تقنية المعلومات';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, region_id, created_by)
SELECT 2, 2, 1, id, 'إدارة المشتريات', 1, 1 FROM job_titles WHERE name = 'مدير المشتريات';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, region_id, created_by)
SELECT 3, 3, 3, id, '', 5, 1 FROM job_titles WHERE name = 'الرئيس التنفيذي';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, region_id, created_by)
SELECT 4, 4, 4, id, 'مكتب إدارة المشاريع', 2, 1 FROM job_titles WHERE name = 'مدير المشاريع';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, title_other, department, created_by)
SELECT 5, 5, 5, id, 'مستشار التحول الرقمي', 'التحول الرقمي', 1 FROM job_titles WHERE is_other = 1;

INSERT OR IGNORE INTO contacts (id, person_id, kind, value, created_by) VALUES
    (1, 1, 'mobile', '966500000001', 1),
    (2, 1, 'email',  'ahmed.demo@example.com', 1),
    (3, 2, 'mobile', '966500000002', 1),
    (4, 3, 'mobile', '966500000003', 1),
    (5, 4, 'email',  'noura.sample@example.com', 1),
    (6, 5, 'mobile', '966500000005', 1);

INSERT OR IGNORE INTO memos (id, person_id, body, author_id) VALUES
    (1, 1, 'ملاحظة تجريبية: يفضّل التواصل عبر البريد قبل الاجتماعات.', 1);

-- Consultants (legally conditional module): made-up names, so the count and the names-for-
-- authorised-roles rule can be seen. Person 1 has two, person 3 has one. The third consultant's
-- contract has ended (inactive): it cannot be linked.
INSERT OR IGNORE INTO consultants (id, name, contract_ref, status) VALUES
    (1, 'مستشار تجريبي أ', 'TEST-001', 'active'),
    (2, 'مستشار تجريبي ب', 'TEST-002', 'active'),
    (3, 'مستشار تجريبي ج', 'TEST-003', 'inactive');
INSERT OR IGNORE INTO consultant_links (id, consultant_id, person_id, linked_by) VALUES
    (1, 1, 1, 1),
    (2, 2, 1, 1),
    (3, 1, 3, 1);

-- Two Excel rows sent by the test user, waiting for the platform admin (FR-06). The second one
-- names an entity that does not exist yet: it is created only if the entry is approved.
INSERT OR IGNORE INTO entries (id, source, line, name_ar, name_en, sector, entity, department, region, title, mobile, email, note, submitted_by) VALUES
    (1, 'excel', 2, 'ريم المراجعة', 'Reem Review', '', 'جامعة تجريبية', 'عمادة التطوير', 'منطقة مكة المكرمة', 'الرئيس التنفيذي', '0500000011', 'reem.review@example.com', '', 2),
    (2, 'excel', 3, 'عمر المعلّق', '', 'الصحة والرعاية الاجتماعية', 'مركز صحي تجريبي', '', '', 'مدير المشاريع', '0500000012', '', 'من ملف Excel تجريبي', 2);
