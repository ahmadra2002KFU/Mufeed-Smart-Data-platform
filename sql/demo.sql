-- Test data for the prototype. Loaded only when the server starts with --demo AND the persons
-- table is empty. Every name, number and email here is made up.

INSERT OR IGNORE INTO users (id, name, role) VALUES
    (1, 'مدير المنصة (تجريبي)', 'admin'),
    (2, 'مستخدم تجريبي', 'user'),
    (3, 'فريق CRM (تجريبي)', 'crm');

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

INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, created_by)
SELECT 1, 1, 1, id, 'الإدارة العامة لتقنية المعلومات', 1 FROM job_titles WHERE name = 'مدير تقنية المعلومات';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, created_by)
SELECT 2, 2, 1, id, 'إدارة المشتريات', 1 FROM job_titles WHERE name = 'مدير المشتريات';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, created_by)
SELECT 3, 3, 3, id, '', 1 FROM job_titles WHERE name = 'الرئيس التنفيذي';
INSERT OR IGNORE INTO positions (id, person_id, entity_id, job_title_id, department, created_by)
SELECT 4, 4, 4, id, 'مكتب إدارة المشاريع', 1 FROM job_titles WHERE name = 'مدير المشاريع';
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
