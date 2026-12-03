#include "SettingsKit.h"

#include "widgets/Icon.h"
#include "widgets/InfoNote.h"
#include "widgets/Motion.h"
#include "widgets/Shell.h"
#include "widgets/Text.h"

#include <QAbstractItemView>
#include <QDir>
#include <QEvent>
#include <QHash>
#include <QHBoxLayout>
#include <QPainter>
#include <QPainterPath>
#include <QVBoxLayout>

namespace SettingsKit {

QString notInBuild()
{
    return QStringLiteral("Not in this XSEmu Core build yet.");
}

Row::Row(const QString& label, const QString& help, QWidget* parent)
    : QWidget(parent)
    , m_row(new QHBoxLayout(this))
    , m_help(new Label(help, Label::Style::Small, Theme::Role::Text2))
    , m_why(new Label({}, Label::Style::Caption, Theme::Role::Text3))
{
    m_row->setContentsMargins(20, 14, 20, 14);
    m_row->setSpacing(24);
    auto* text = new QVBoxLayout;
    text->setSpacing(3);
    auto* title = new Label(label, Label::Style::BodyMedium);
    title->setWordWrap(true);
    text->addWidget(title);
    m_help->setWordWrap(true);
    m_help->setVisible(!help.isEmpty());
    text->addWidget(m_help);
    m_why->setWordWrap(true);
    m_why->hide();
    text->addWidget(m_why);
    m_row->addLayout(text, 1);
}

void Row::addControl(QWidget* w)
{
    m_row->addWidget(w, 0, Qt::AlignVCenter);
}

void Row::setHelp(const QString& help)
{
    m_help->setText(help);
    m_help->setVisible(!help.isEmpty());
}

void Row::setUnavailable(const QString& why)
{
    for (int i = 1; i < m_row->count(); ++i) {
        if (QWidget* w = m_row->itemAt(i)->widget())
            w->setEnabled(false);
    }
    m_why->setText(why);
    m_why->show();
}

void Row::setAvailable()
{
    for (int i = 1; i < m_row->count(); ++i) {
        if (QWidget* w = m_row->itemAt(i)->widget())
            w->setEnabled(true);
    }
    m_why->hide();
}

void Row::setBorder(bool on)
{
    m_border = on;
    update();
}

void Row::paintEvent(QPaintEvent*)
{
    // a hairline above every row but the first in its panel
    QLayout* l = parentWidget() ? parentWidget()->layout() : nullptr;
    if (!m_border || !l || l->indexOf(this) <= 0)
        return;
    QPainter p(this);
    p.fillRect(QRect(0, 0, width(), 1), Theme::color(Theme::Role::Divider));
}

namespace {

// Anything that is not a row, padded like one and ruled off from the row above it.
class Block : public QWidget {
public:
    explicit Block(QWidget* w, int spacingBefore)
    {
        auto* v = new QVBoxLayout(this);
        v->setContentsMargins(20, 14 + spacingBefore / 2, 20, 16);
        v->addWidget(w);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        QLayout* l = parentWidget() ? parentWidget()->layout() : nullptr;
        if (!l || l->indexOf(this) <= 0)
            return;
        QPainter p(this);
        p.fillRect(QRect(0, 0, width(), 1), Theme::color(Theme::Role::Divider));
    }
};

}

void Section::caps(const QString& text) const
{
    auto* shell = new Shell(text);
    body->addWidget(shell);
    *group = shell->body();
}

QVBoxLayout* Section::panel() const
{
    if (!*group) {
        auto* shell = new Shell;
        shell->setHeaderVisible(false);
        body->addWidget(shell);
        *group = shell->body();
    }
    return *group;
}

Row* Section::row(const QString& label, const QString& help, QWidget* control) const
{
    auto* r = new Row(label, help);
    if (control)
        r->addControl(control);
    panel()->addWidget(r);
    return r;
}

void Section::add(QWidget* w, int spacingBefore) const
{
    if (auto* note = qobject_cast<InfoNote*>(w); note && *group) {
        // a group's note reads as the shell's footer
        auto* shell = qobject_cast<Shell*>((*group)->parentWidget()->parentWidget());
        note->setPlain(true);
        shell->layout()->addWidget(note);
        return;
    }
    panel()->addWidget(new Block(w, spacingBefore));
}

void Section::finish() const
{
    body->addStretch(1);
}

QString sectionIcon(const QString& title)
{
    static const QHash<QString, QString> icons{
        {QStringLiteral("Console"), QStringLiteral("gamepad")},     {QStringLiteral("Network"), QStringLiteral("network-off")},
        {QStringLiteral("Shaders"), QStringLiteral("bolt")},        {QStringLiteral("Run profile"), QStringLiteral("chip")},
        {QStringLiteral("Overlay"), QStringLiteral("overlay")},     {QStringLiteral("Game folders"), QStringLiteral("folder")},
        {QStringLiteral("Input"), QStringLiteral("keyboard")},      {QStringLiteral("Graphics"), QStringLiteral("monitor")},
        {QStringLiteral("Logs & crash reports"), QStringLiteral("file")}, {QStringLiteral("Updates"), QStringLiteral("refresh")},
        {QStringLiteral("About"), QStringLiteral("info")},
    };
    return icons.value(title);
}

namespace {

// The section's glyph on a raised 40 px tile, beside its title.
class HeadingTile : public QWidget {
public:
    explicit HeadingTile(QString icon)
        : m_icon(std::move(icon))
    {
        setFixedSize(40, 40);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setPen(QPen(c.borderStrong, 1));
        p.setBrush(c.raised);
        p.drawRoundedRect(QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5), 11, 11);
        Icon::paint(p, QRectF(rect()), m_icon, c.text, 20);
    }

private:
    QString m_icon;
};

}

Section makeSection(const QString& title, const QString& description)
{
    auto* page = new QWidget;
    auto* centre = new QHBoxLayout(page);
    centre->setContentsMargins(Metrics::PagePadding, Metrics::S12, Metrics::PagePadding, 64);
    auto* column = new QWidget;
    column->setMaximumWidth(760);
    column->setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Preferred);
    centre->addStretch(1);
    centre->addWidget(column, 1000);
    centre->addStretch(1);
    auto* v = new QVBoxLayout(column);
    v->setContentsMargins(0, 0, 0, 0);
    v->setSpacing(Metrics::S6);
    auto** group = new QVBoxLayout*(nullptr);
    QObject::connect(page, &QObject::destroyed, [group] { delete group; });
    if (title.isEmpty())
        return {page, v, group};
    auto* head = new QHBoxLayout;
    head->setContentsMargins(0, 0, 0, Metrics::S4);
    head->setSpacing(16);
    if (const QString icon = sectionIcon(title); !icon.isEmpty())
        head->addWidget(new HeadingTile(icon), 0, Qt::AlignTop);
    auto* text = new QVBoxLayout;
    text->setSpacing(4);
    text->addWidget(new Label(title, Label::Style::SectionTitle));
    auto* d = new Label(description, Label::Style::Small, Theme::Role::Text2);
    d->setWordWrap(true);
    text->addWidget(d);
    head->addLayout(text, 1);
    v->addLayout(head);
    return {page, v, group};
}

void Dropdown::paintEvent(QPaintEvent*)
{
    const Palette& c = Theme::instance().palette();
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    if (!isEnabled())
        p.setOpacity(Metrics::DisabledOpacity);
    const bool hover = underMouse() && isEnabled();
    const QRectF r = QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5);
    p.setPen(QPen(hasFocus() ? Theme::withAlpha(c.accent, 0.8) : hover ? Motion::mix(c.borderStrong, c.text3, 0.35) : c.borderStrong, 1));
    p.setBrush(hover ? c.raised : c.well);
    p.drawRoundedRect(r, Metrics::RadiusLg, Metrics::RadiusLg);
    p.setFont(Theme::font(13));
    p.setPen(c.text);
    QRect text = rect().adjusted(12, 0, -30, 0);
    if (const QIcon icon = itemIcon(currentIndex()); !icon.isNull()) {
        const QSize s = iconSize();
        icon.paint(&p, QRect(QPoint(text.left(), (height() - s.height()) / 2), s));
        text.setLeft(text.left() + s.width() + 8);
    }
    p.drawText(text, Qt::AlignVCenter | Qt::AlignLeft, QFontMetrics(p.font()).elidedText(currentText(), Qt::ElideRight, text.width()));
    Icon::paint(p, QRectF(width() - 24, (height() - 12) / 2.0, 12, 12), QStringLiteral("chevron-down"), c.text2, 12);
}

bool Dropdown::event(QEvent* e)
{
    if (e->type() == QEvent::Enter || e->type() == QEvent::Leave)
        update();
    return QComboBox::event(e);
}

QComboBox* dropdown(const QList<QPair<QString, QVariant>>& items, const QVariant& current, int width)
{
    auto* c = new Dropdown;
    for (const auto& it : items)
        c->addItem(it.first, it.second);
    const int i = c->findData(current);
    c->setCurrentIndex(i >= 0 ? i : 0);
    c->setFixedSize(width, 32);
    c->setCursor(Qt::PointingHandCursor);
    // Long option labels (two same-named runners tell apart by their
    // description) ellipsize in the popup instead of running past it.
    c->view()->setTextElideMode(Qt::ElideRight);
    return c;
}

Label* status(const QString& text, Theme::Role role)
{
    auto* l = new Label(text, Label::Style::SmallMedium, role);
    l->setAlignment(Qt::AlignRight | Qt::AlignVCenter);
    return l;
}

namespace {

class KeyCap : public QWidget {
public:
    explicit KeyCap(QString key)
        : m_key(std::move(key))
    {
        const QFontMetrics fm(Theme::mono(11));
        setFixedSize(fm.horizontalAdvance(m_key) + 16, 24);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        const QRectF r = QRectF(rect()).adjusted(0.5, 0.5, -0.5, -1.5);
        p.setPen(QPen(Theme::color(Theme::Role::BorderStrong), 1));
        p.setBrush(Theme::color(Theme::Role::Raised));
        p.drawRoundedRect(r.translated(0, 1), 6, 6);
        p.drawRoundedRect(r, 6, 6);
        p.setFont(Theme::mono(11));
        p.setPen(Theme::color(Theme::Role::Text));
        p.drawText(r, Qt::AlignCenter, m_key);
    }

private:
    QString m_key;
};

}

namespace {

class ShowWatcher : public QObject {
public:
    ShowWatcher(QWidget* w, std::function<void()> f)
        : QObject(w)
        , m_f(std::move(f))
    {
        w->installEventFilter(this);
    }

protected:
    bool eventFilter(QObject*, QEvent* e) override
    {
        if (e->type() == QEvent::Show)
            m_f();
        return false;
    }

private:
    std::function<void()> m_f;
};

}

void onShow(QWidget* w, std::function<void()> f)
{
    new ShowWatcher(w, std::move(f));
}

QWidget* keyCap(const QString& key)
{
    return new KeyCap(key);
}

PathField::PathField(const QString& path, QWidget* parent)
    : QWidget(parent)
{
    setFixedHeight(32);
    setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Fixed);
    setPath(path);
    connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
}

void PathField::setPath(const QString& path)
{
    m_path = QDir::toNativeSeparators(path);
    setToolTip(m_path);
    update();
}

void PathField::paintEvent(QPaintEvent*)
{
    QPainter p(this);
    p.setRenderHint(QPainter::Antialiasing);
    QPainterPath path;
    path.addRoundedRect(QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5), 8, 8);
    p.fillPath(path, Theme::color(Theme::Role::Hover));
    p.setPen(QPen(Theme::color(Theme::Role::Border), 1));
    p.drawPath(path);
    p.setFont(Theme::mono(12));
    p.setPen(Theme::color(Theme::Role::Text));
    const QRect text = rect().adjusted(12, 0, -12, 0);
    p.drawText(text, Qt::AlignVCenter | Qt::AlignLeft, QFontMetrics(p.font()).elidedText(m_path, Qt::ElideMiddle, text.width()));
}

}
