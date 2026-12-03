#include "Button.h"

#include "Icon.h"
#include "Motion.h"

#include <QEnterEvent>
#include <QFocusEvent>
#include <QPainter>
#include <QPainterPath>

Button::Button(const QString& text, Variant variant, Size size, const QString& icon, QWidget* parent)
    : QAbstractButton(parent)
    , m_variant(variant)
    , m_size(size)
    , m_icon(icon)
    , m_hoverT(new Tween(this, Motion::Fast))
    , m_pressT(new Tween(this, 90))
{
    setText(text);
    setCursor(Qt::PointingHandCursor);
    setFocusPolicy(Qt::StrongFocus);
    setSizePolicy(QSizePolicy::Fixed, QSizePolicy::Fixed);
    setAttribute(Qt::WA_Hover);
    connect(this, &QAbstractButton::pressed, this, [this] { m_pressT->to(1); });
    connect(this, &QAbstractButton::released, this, [this] {
        m_pressT->setDuration(Motion::Base);
        m_pressT->to(0);
    });
    connect(&Theme::instance(), &Theme::changed, this, [this] { updateGeometry(); update(); });
}

void Button::setVariant(Variant v)
{
    if (v == m_variant)
        return;
    m_variant = v;
    updateGeometry();
    update();
}
void Button::setButtonSize(Size s)
{
    if (s == m_size)
        return;
    m_size = s;
    updateGeometry();
    update();
}
// unchanged values return early: a geometry update relays out the whole page around the button
void Button::setIconName(const QString& icon)
{
    if (icon == m_icon)
        return;
    m_icon = icon;
    updateGeometry();
    update();
}

void Button::setAttachment(Attachment attachment)
{
    if (m_attachment == attachment)
        return;
    m_attachment = attachment;
    update();
}

QFont Button::textFont() const
{
    const int px = m_size == Size::Large ? 14 : 13;
    const bool strong = m_variant == Variant::Primary || m_variant == Variant::Danger;
    return Theme::font(px, strong ? 600 : 500);
}

int Button::padLeft() const
{
    if (m_size == Size::Large)
        return m_icon.isEmpty() ? 16 : 13;
    return m_icon.isEmpty() ? 12 : 10;
}

int Button::padRight() const
{
    return m_size == Size::Large ? 16 : 12;
}

QSize Button::sizeHint() const
{
    const QFontMetrics fm(textFont());
    const QString text = label();
    int w = padLeft() + padRight() + fm.horizontalAdvance(text);
    if (!m_icon.isEmpty())
        w += iconSize() + (text.isEmpty() ? 0 : 7);
    if (text.isEmpty() && !m_icon.isEmpty())
        w = int(m_size);
    return {w, int(m_size)};
}

void Button::setCompact(bool compact)
{
    if (compact != m_compact) {
        m_compact = compact;
        updateGeometry();
        update();
    }
    // The label is the only thing that says what an icon-only button does, and a refresh may have
    // replaced the tooltip since the last stage change, so the fallback follows the button's state
    // every time this is called.
    if (m_compact) {
        if (toolTip().isEmpty())
            setToolTip(text());
    } else if (toolTip() == text()) {
        setToolTip({});
    }
}

void Button::enterEvent(QEnterEvent* e)
{
    m_hover = true;
    m_hoverT->to(1);
    QAbstractButton::enterEvent(e);
}

void Button::leaveEvent(QEvent* e)
{
    m_hover = false;
    m_hoverT->to(0);
    QAbstractButton::leaveEvent(e);
}

void Button::changeEvent(QEvent* e)
{
    if (e->type() == QEvent::EnabledChange) {
        setCursor(isEnabled() ? Qt::PointingHandCursor : Qt::ArrowCursor);
        if (!isEnabled())
            m_hoverT->set(0);
    }
    QAbstractButton::changeEvent(e);
}

void Button::paintEvent(QPaintEvent*)
{
    const Palette& c = Theme::instance().palette();
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    // a disabled primary goes quiet instead of see-through: on a dark page a faded white reads as grime
    const bool quietPrimary = !isEnabled() && (m_variant == Variant::Primary || m_variant == Variant::Danger);
    if (!isEnabled() && !quietPrimary)
        p.setOpacity(Metrics::DisabledOpacity);

    const qreal radius = m_size == Size::Tiny ? 7 : 8;
    QRectF r = QRectF(rect()).adjusted(1, 1, -1, -1);
    if (m_attachment == Attachment::Left)
        r.setRight(rect().right());
    else if (m_attachment == Attachment::Right)
        r.setLeft(rect().left());
    const qreal h = isEnabled() ? m_hoverT->value() : 0;
    const qreal press = isEnabled() ? m_pressT->value() : 0;
    if (press > 0 && m_attachment == Attachment::None) {
        // the whole button gives a little under the pointer (scale 0.97)
        const qreal s = 1.0 - 0.03 * press;
        p.translate(r.center());
        p.scale(s, s);
        p.translate(-r.center());
    }

    QColor fill = Qt::transparent;
    QColor fg = c.text;
    QColor ring = Qt::transparent;
    const auto over = [h](QColor base, const QColor& to) { return Motion::mix(base, to, h); };
    switch (m_variant) {
    case Variant::Primary:
        // the strongest thing on a page is the text colour itself; the accent stays for progress
        fill = over(c.text, Theme::instance().isDark() ? QColor(0xFF, 0xFF, 0xFF) : QColor(0x33, 0x33, 0x33));
        fg = c.bg;
        break;
    case Variant::Danger:
        fill = over(c.danger, c.danger.lighter(110));
        fg = Theme::instance().isDark() ? c.bg : QColor(Qt::white);
        break;
    case Variant::Secondary:
    case Variant::DangerSecondary:
        fill = over(c.well, c.raised);
        fg = m_variant == Variant::DangerSecondary ? c.danger : c.text;
        ring = over(c.borderStrong, Motion::mix(c.borderStrong, c.text3, 0.35));
        break;
    case Variant::Ghost:
        fg = Motion::mix(isChecked() ? c.text : c.text2, c.text, h);
        fill = isChecked() ? c.raised : Theme::withAlpha(c.raised, h);
        break;
    case Variant::DangerGhost:
        fg = c.danger;
        fill = Theme::withAlpha(c.dangerSoft, h);
        break;
    case Variant::Soft:
        fill = over(c.accentSoft, Theme::withAlpha(c.accent, 0.22));
        fg = c.accentText;
        break;
    case Variant::Link:
        fg = over(c.accentText, Motion::mix(c.accentText, c.text, 0.4));
        fill = Theme::withAlpha(c.accentSoft, h * 0.8);
        break;
    case Variant::OnArt:
        fill = QColor(0, 0, 0, int(110 + 40 * h));
        ring = QColor(255, 255, 255, int(36 + 24 * h));
        fg = QColor(Qt::white);
        break;
    }

    if (quietPrimary) {
        fill = c.raised;
        fg = c.text3;
    }
    const auto shape = [](const QRectF& box, qreal rad, Attachment attachment) {
        qreal tl = rad, tr = rad, br = rad, bl = rad;
        if (attachment == Attachment::Left) {
            tr = 0;
            br = 0;
        } else if (attachment == Attachment::Right) {
            tl = 0;
            bl = 0;
        }
        QPainterPath path;
        path.moveTo(box.left() + tl, box.top());
        path.lineTo(box.right() - tr, box.top());
        if (tr > 0)
            path.quadTo(box.right(), box.top(), box.right(), box.top() + tr);
        else
            path.lineTo(box.right(), box.top());
        path.lineTo(box.right(), box.bottom() - br);
        if (br > 0)
            path.quadTo(box.right(), box.bottom(), box.right() - br, box.bottom());
        else
            path.lineTo(box.right(), box.bottom());
        path.lineTo(box.left() + bl, box.bottom());
        if (bl > 0)
            path.quadTo(box.left(), box.bottom(), box.left(), box.bottom() - bl);
        else
            path.lineTo(box.left(), box.bottom());
        path.lineTo(box.left(), box.top() + tl);
        if (tl > 0)
            path.quadTo(box.left(), box.top(), box.left() + tl, box.top());
        else
            path.lineTo(box.left(), box.top());
        path.closeSubpath();
        return path;
    };
    const QPainterPath path = shape(r, radius, m_attachment);
    if (fill.alpha() > 0)
        p.fillPath(path, fill);
    if (ring.alpha() > 0) {
        p.setPen(QPen(ring, 1));
        p.setBrush(Qt::NoBrush);
        p.drawPath(shape(r.adjusted(0.5, 0.5, -0.5, -0.5), qMax(0.0, radius - 0.5), m_attachment));
    }
    if (m_attachment == Attachment::Left) {
        p.setPen(QPen(Theme::withAlpha(fg, 0.24), 1));
        p.drawLine(QPointF(r.right() - 0.5, r.top() + radius), QPointF(r.right() - 0.5, r.bottom() - radius));
    }
    if (m_focusRing && hasFocus() && isEnabled()) {
        p.setPen(QPen(Theme::withAlpha(c.accent, 0.9), 1.5));
        p.setBrush(Qt::NoBrush);
        p.drawPath(shape(r.adjusted(-0.25, -0.25, 0.25, 0.25), radius, m_attachment));
    }

    const QFont f = textFont();
    const QFontMetrics fm(f);
    const QString label = this->label();
    const int textW = fm.horizontalAdvance(label);
    const int contentW = (m_icon.isEmpty() ? 0 : iconSize() + (label.isEmpty() ? 0 : 7)) + textW;
    int x = label.isEmpty() ? (width() - contentW) / 2 : padLeft();
    if (sizePolicy().horizontalPolicy() != QSizePolicy::Fixed)
        x = (width() - contentW) / 2;
    if (!m_icon.isEmpty()) {
        Icon::paint(p, QRectF(x, 0, iconSize(), height()), m_icon, fg, iconSize());
        x += iconSize() + 7;
    }
    if (!label.isEmpty()) {
        p.setFont(f);
        p.setPen(fg);
        p.drawText(QRect(x, 0, textW + 2, height()), Qt::AlignVCenter | Qt::AlignLeft, label);
    }
}

void Button::focusInEvent(QFocusEvent* e)
{
    m_focusRing = e->reason() == Qt::TabFocusReason || e->reason() == Qt::BacktabFocusReason || e->reason() == Qt::ShortcutFocusReason;
    QAbstractButton::focusInEvent(e);
}

void Button::focusOutEvent(QFocusEvent* e)
{
    m_focusRing = false;
    QAbstractButton::focusOutEvent(e);
}
