//! Writes a deliberately messy sample upload file (made-up data) to test the Excel import:
//! a title row above the headers, non-template header names, an unknown column, Arabic-Indic
//! digits, mobiles typed as numbers, a new entity, duplicates and errors.
//! Run: cargo run --example sample_upload -- "Claude Docs/sample-upload.xlsx"

use rust_xlsxwriter::{Workbook, XlsxError};

fn main() -> Result<(), XlsxError> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "sample-upload.xlsx".into());
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("ورقة1")?.set_right_to_left(true);
    ws.write_string(0, 0, "قائمة جهات التواصل (بيانات تجريبية)")?;
    let headers = ["الاسم", "Name (English)", "القطاع", "اسم الجهة", "القسم", "المنصب", "رقم الجوال", "Email", "ملاحظات", "تاريخ الإضافة"];
    for (c, h) in headers.iter().enumerate() {
        ws.write_string(2, c as u16, *h)?;
    }
    // (name, english, sector, entity, department, title, mobile, email, note) — expected result in the comment.
    let rows: [[&str; 9]; 9] = [
        ["ريم الاختبار", "Reem Test", "", "وزارة تجريبية للخدمات", "إدارة الشراكات", "مدير المشاريع", "#551230001", "reem@example.com", "تم اللقاء في المعرض"], // ready (mobile as a number)
        ["ماجد التجريبي", "", "", "الوزاره التجريبيه", "", "الرئيس التنفيذي", "٠٥٥١٢٣٠٠٠٢", "", ""], // ready (alias, ه/ة, Arabic digits)
        ["Lina Sample", "", "السياحة والضيافة", "منتجع تجريبي جديد", "المبيعات", "مدير مبيعات", "+966 55 123 0003", "lina@example.com", ""], // ready (new entity, title -> أخرى)
        ["مكرر من النظام", "", "", "مستشفى تجريبي", "", "مدير المشاريع", "0500000005", "", ""], // duplicate of demo person 5
        ["مكرر داخل الملف", "", "", "جامعة تجريبية", "", "مدير المشاريع", "0551230001", "", ""], // duplicate of the first row
        ["جهة مجهولة", "", "", "شركة لا يعرفها النظام", "", "مدير المشتريات", "0551230006", "", ""], // error: unknown entity, no sector
        ["رقم خاطئ", "", "", "جامعة تجريبية", "", "مدير المشتريات", "12345", "", ""], // error: mobile
        ["", "", "", "", "", "", "", "", ""], // empty: skipped
        ["بدون مسمى", "", "", "جامعة تجريبية", "", "", "0551230009", "", ""], // error: title missing
    ];
    for (r, row) in rows.iter().enumerate() {
        let line = r as u32 + 3;
        for (c, v) in row.iter().enumerate() {
            if let Some(n) = v.strip_prefix('#') {
                ws.write_number(line, c as u16, n.parse::<f64>().unwrap())?;
            } else if !v.is_empty() {
                ws.write_string(line, c as u16, *v)?;
            }
        }
        if !row.iter().all(|v| v.is_empty()) {
            ws.write_string(line, 9, "2026-11-30")?;
        }
    }
    wb.save(&path)?;
    println!("written {path}");
    Ok(())
}
