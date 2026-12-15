"""Fake business cards for developing and measuring the internal card reader (decision #34).

Every name, number and email here is made up; entities are the demo entities of sql/demo.sql plus
new invented ones. Each card is an HTML page rendered by a headless browser (Edge or Chrome), then
some are turned into "phone photos": placed on a desk colour, tilted, blurred, unevenly lit and
saved as JPEG. The correct values go to truth.xlsx (one row per photo), read by
`smart_directory --read-cards <folder>`.

    python tools/make_fake_cards.py <output folder> [browser.exe]
"""

import random
import subprocess
import sys
import tempfile
from pathlib import Path

from openpyxl import Workbook
from PIL import Image, ImageDraw, ImageEnhance, ImageFilter

# name_ar, name_en, entity_ar, entity_en, title_ar, title_en, department, mobile as printed, email
PEOPLE = [
    ("خالد سعد المطيري", "Khalid Saad Almutairi", "وزارة تجريبية للخدمات", "Ministry of Demo Services", "مدير تقنية المعلومات", "IT Director", "الإدارة العامة لتقنية المعلومات", "050 123 4501", "k.almutairi@example.com"),
    ("نورة عبدالله القحطاني", "Noura Abdullah Alqahtani", "هيئة تجريبية للتنظيم", "Demo Regulatory Authority", "مدير المشتريات", "Procurement Manager", "إدارة المشتريات", "+966 55 234 5602", "noura.q@example.com"),
    ("فيصل محمد الدوسري", "Faisal Mohammed Aldossary", "شركة الطاقة التجريبية", "Demo Energy Co", "الرئيس التنفيذي", "Chief Executive Officer", "", "0561234503", "f.aldossary@example.com"),
    ("ريم ناصر الشهري", "Reem Nasser Alshehri", "شركة الاتصالات التجريبية", "Demo Telecom", "مدير المشاريع", "Project Manager", "مكتب إدارة المشاريع", "٠٥٠٥٦٧٨٩٠٤", "reem.s@example.com"),
    ("عبدالرحمن علي الزهراني", "Abdulrahman Ali Alzahrani", "مستشفى تجريبي", "Demo Hospital", "مدير تقنية المعلومات", "Head of IT", "إدارة التحول الرقمي", "+966 50 765 4305", "a.alzahrani@example.com"),
    ("سارة إبراهيم العنزي", "Sarah Ibrahim Alanazi", "جامعة تجريبية", "Demo University", "مدير المشاريع", "Projects Manager", "عمادة التطوير", "054 987 6506", "s.alanazi@example.com"),
    ("محمد حسن الغامدي", "Mohammed Hassan Alghamdi", "شركة النخبة للتطوير العقاري", "Elite Real Estate Development", "مدير المبيعات", "Sales Manager", "إدارة المبيعات", "0533344507", "m.ghamdi@example.com"),
    ("هند سلطان الحربي", "Hind Sultan Alharbi", "بنك تجريبي للاستثمار", "Demo Investment Bank", "مستشار أول", "Senior Advisor", "إدارة الخدمات المصرفية للشركات", "+966 59 111 2208", "hind.harbi@example.com"),
    ("تركي فهد السبيعي", "Turki Fahad Alsubaie", "وزارة تجريبية للخدمات", "Ministry of Demo Services", "مدير المشتريات", "Purchasing Director", "إدارة العقود والمشتريات", "0502223309", "t.alsubaie@example.com"),
    ("لمى خالد العمري", "Lama Khalid Alomari", "شركة الطاقة التجريبية", "Demo Energy Co", "مدير المشاريع", "Project Manager", "إدارة المشاريع الرأسمالية", "055 444 3310", "lama.o@example.com"),
    ("بندر عمر القرني", "Bandar Omar Alqarni", "هيئة تجريبية للتنظيم", "Demo Regulatory Authority", "الرئيس التنفيذي", "CEO", "", "+966 56 789 0011", "b.alqarni@example.com"),
    ("أمل يوسف البلوي", "Amal Yousef Albalawi", "مؤسسة تجريبية للخدمات اللوجستية", "Demo Logistics Est.", "مدير العمليات", "Operations Manager", "إدارة العمليات", "0597778812", "amal.b@example.com"),
    ("ماجد صالح الشمري", "Majed Saleh Alshammari", "جامعة تجريبية", "Demo University", "مدير تقنية المعلومات", "IT Manager", "عمادة تقنية المعلومات", "٠٥٤٣٢١٠٩١٣", "majed.sh@example.com"),
    ("دانة أحمد الرشيد", "Dana Ahmed Alrasheed", "شركة الاتصالات التجريبية", "Demo Telecom", "مدير المشتريات", "Procurement Lead", "إدارة سلاسل الإمداد", "+966 50 246 8014", "dana.r@example.com"),
    ("سلمان عادل الجهني", "Salman Adel Aljohani", "مستشفى تجريبي", "Demo Hospital", "الرئيس التنفيذي", "Chief Executive Officer", "", "0581357915", "s.aljohani@example.com"),
    ("أروى منصور العسيري", "Arwa Mansour Alasiri", "شركة الرواد للحلول التقنية", "Pioneers Tech Solutions", "مدير تطوير الأعمال", "Business Development Manager", "إدارة تطوير الأعمال", "053 864 2016", "arwa.a@example.com"),
    ("يزيد ماجد العتيبي", "Yazeed Majed Alotaibi", "وزارة تجريبية للخدمات", "Ministry of Demo Services", "مدير المشاريع", "Project Manager", "وكالة المشاريع", "0509753117", "y.alotaibi@example.com"),
    ("غادة سعيد الخالدي", "Ghada Saeed Alkhaldi", "بنك تجريبي للاستثمار", "Demo Investment Bank", "مدير المشتريات", "Procurement Manager", "إدارة المشتريات", "+966 55 864 2018", "ghada.k@example.com"),
    ("نايف بدر الحارثي", "Naif Badr Alharthi", "شركة الطاقة التجريبية", "Demo Energy Co", "مدير تقنية المعلومات", "Chief Information Officer", "قطاع تقنية المعلومات", "056 975 3119", "naif.h@example.com"),
    ("جود فارس المالكي", "Joud Fares Almalki", "جامعة تجريبية", "Demo University", "الرئيس التنفيذي", "President", "", "0544433220", "joud.m@example.com"),
]

FONTS = ["Dubai", "Segoe UI", "Tahoma", "Arial", "Sakkal Majalla", "Simplified Arabic", "Traditional Arabic", "Times New Roman"]
CITIES = ["الرياض", "جدة", "الدمام", "الخبر", "المدينة المنورة", "أبها"]
COLOURS = [("#1e0070", "#ffffff"), ("#0b3d2e", "#ffffff"), ("#ffffff", "#1a1a1a"), ("#f4efe6", "#2b2b2b"), ("#7a1f2b", "#ffffff")]

STYLE = """
* { margin: 0; padding: 0; box-sizing: border-box; }
html, body { width: 1050px; height: 600px; overflow: hidden; }
body { font-family: '{font}', Tahoma, sans-serif; background: {bg}; color: {fg}; position: relative; }
.ar { direction: rtl; text-align: right; }
.en { direction: ltr; text-align: left; font-family: '{font_en}', Arial, sans-serif; }
.name { font-size: {name_size}px; font-weight: 700; }
.title { font-size: 28px; margin-top: 8px; opacity: .9; }
.dept { font-size: 24px; margin-top: 4px; opacity: .8; }
.org { font-size: 30px; font-weight: 700; }
.contact { font-size: 24px; line-height: 1.6; }
.rule { height: 4px; background: {accent}; margin: 18px 0; }
"""

# Three layouts: Arabic and English halves side by side, Arabic on top and contacts below,
# English only (Arabic entity name kept, as many bilingual cards do).
def layout_html(i, p, rnd):
    name_ar, name_en, org_ar, org_en, title_ar, title_en, dept, mobile, email = p
    bg, fg = rnd.choice(COLOURS)
    accent = "#b9a7e6" if bg != "#ffffff" else "#5a2ca0"
    font = rnd.choice(FONTS)
    font_en = rnd.choice(["Arial", "Segoe UI", "Calibri", "Times New Roman"])
    city = rnd.choice(CITIES)
    phone = f"هاتف: +966 11 {rnd.randint(200, 499)} {rnd.randint(1000, 9999)}"
    style = STYLE.replace("{font}", font).replace("{font_en}", font_en).replace("{bg}", bg).replace("{fg}", fg)
    style = style.replace("{accent}", accent).replace("{name_size}", str(rnd.choice([38, 42, 46])))
    kind = i % 3
    dept_ar = f'<div class="dept">{dept}</div>' if dept else ""
    if kind == 0:
        body = f"""
<div class="ar" style="position:absolute; right:50px; top:50px; width:440px">
  <div class="org">{org_ar}</div><div class="rule"></div>
  <div class="name">{name_ar}</div><div class="title">{title_ar}</div>{dept_ar}
</div>
<div class="en" style="position:absolute; left:50px; top:50px; width:440px">
  <div class="org">{org_en}</div><div class="rule"></div>
  <div class="name">{name_en}</div><div class="title">{title_en}</div>
</div>
<div class="en contact" style="position:absolute; left:50px; bottom:40px">M: {mobile}<br>E: {email}</div>
<div class="ar contact" style="position:absolute; right:50px; bottom:40px">{phone}<br>{city} - المملكة العربية السعودية</div>"""
    elif kind == 1:
        body = f"""
<div class="ar" style="position:absolute; right:60px; top:45px; left:60px">
  <div class="org" style="font-size:34px">{org_ar}</div><div class="rule"></div>
  <div class="name">{name_ar}</div><div class="title">{title_ar}</div>{dept_ar}
  <div class="contact" style="margin-top:30px">جوال: <span dir="ltr">{mobile}</span><br>البريد: <span dir="ltr">{email}</span><br>{city} ص.ب {rnd.randint(1000, 99999)}</div>
</div>"""
    else:
        body = f"""
<div class="en" style="position:absolute; left:60px; top:45px; right:60px">
  <div class="org">{org_en}</div><div class="ar org" style="font-size:26px; margin-top:-34px">{org_ar}</div><div class="rule"></div>
  <div class="name">{name_en}</div><div class="title">{title_en}</div>
  <div class="contact" style="margin-top:30px">Mobile: {mobile}<br>Email: {email}<br>Tel: +966 11 {rnd.randint(200, 499)} {rnd.randint(1000, 9999)}</div>
</div>"""
    return f'<!DOCTYPE html><html lang="ar"><head><meta charset="utf-8"><style>{style}</style></head><body>{body}</body></html>', kind


def phone_photo(img, rnd):
    """A flat card as a phone would take it: on a desk, tilted, a little blurred, uneven light."""
    w, h = img.size
    desk = Image.new("RGB", (int(w * 1.35), int(h * 1.5)), rnd.choice([(92, 70, 52), (200, 200, 196), (60, 60, 64), (150, 120, 90)]))
    card = img.rotate(rnd.uniform(-7, 7), expand=True, resample=Image.BICUBIC, fillcolor=desk.getpixel((0, 0)))
    desk.paste(card, ((desk.width - card.width) // 2 + rnd.randint(-30, 30), (desk.height - card.height) // 2 + rnd.randint(-30, 30)))
    light = Image.new("L", desk.size, 0)
    ImageDraw.Draw(light).ellipse((-desk.width // 2, -desk.height // 2, desk.width, desk.height), fill=60)
    desk = Image.composite(ImageEnhance.Brightness(desk).enhance(0.8), desk, light.filter(ImageFilter.GaussianBlur(120)))
    return desk.filter(ImageFilter.GaussianBlur(rnd.uniform(0.4, 1.2)))


def main():
    out = Path(sys.argv[1])
    browser = sys.argv[2] if len(sys.argv) > 2 else r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
    out.mkdir(parents=True, exist_ok=True)
    rnd = random.Random(34)  # decision #34: the same cards every time
    rows = []
    with tempfile.TemporaryDirectory() as tmp:
        for i, p in enumerate(PEOPLE, start=1):
            html, kind = layout_html(i, p, rnd)
            page = Path(tmp) / f"card{i}.html"
            page.write_text(html, encoding="utf-8")
            shot = Path(tmp) / f"card{i}.png"
            subprocess.run([browser, "--headless", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
                            f"--screenshot={shot}", "--window-size=1050,600", page.as_uri()],
                           check=True, capture_output=True, timeout=60)
            img = Image.open(shot).convert("RGB")
            name = f"card{i:02d}.jpg"
            # Every other card is a "phone photo"; the rest are clean scans.
            if i % 2 == 0:
                img = phone_photo(img, rnd)
            img.save(out / name, quality=rnd.choice([70, 80, 90]))
            name_ar, name_en, org_ar, org_en, title_ar, title_en, dept, mobile, email = p
            # What the card shows: the English-only layout has no Arabic name, title or department.
            arabic = kind != 2
            rows.append({
                "file": name,
                "name_ar": name_ar if arabic else "",
                "name_en": name_en if kind != 1 else "",
                "entity": org_ar,
                "title": title_ar if arabic else title_en,
                "department": dept if arabic else "",
                "mobile": mobile,
                "email": email,
            })
            print(name)
    book = Workbook()
    sheet = book.active
    sheet.title = "truth"
    header = list(rows[0].keys())
    sheet.append(header)
    for r in rows:
        sheet.append([r[h] for h in header])
    book.save(out / "truth.xlsx")
    print(f"{len(rows)} cards and truth.xlsx in {out}")


if __name__ == "__main__":
    main()
