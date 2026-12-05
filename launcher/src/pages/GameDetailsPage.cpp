#include "GameDetailsPage.h"

#include "ArtworkCard.h"
#include "ImportSettingsDialog.h"
#include "RunProfileEditor.h"
#include "RunsWithPicker.h"
#include "ShareSettingsDialog.h"

#include "app/Services.h"
#include "core/EmulatorBuild.h"
#include "core/Format.h"
#include "core/GameOverrides.h"
#include "core/GraphicsPreset.h"
#include "core/LaunchConfig.h"
#include "core/Paths.h"
#include "core/ShaderCacheInfo.h"
#include "shell/LaunchErrors.h"
#include "widgets/Badge.h"
#include "widgets/Button.h"
#include "widgets/Motion.h"
#include "widgets/PixelBar.h"
#include "widgets/Shell.h"
#include "widgets/CoverThumb.h"
#include "widgets/Icon.h"
#include "widgets/SegmentedControl.h"
#include "widgets/Text.h"
#include "widgets/Toggle.h"

#include <QDesktopServices>
#include <QDir>
#include <QFileInfo>
#include <QGridLayout>
#include <QHBoxLayout>
#include <QLineEdit>
#include <QLinearGradient>
#include <QLocale>
#include <QMenu>
#include <QMouseEvent>
#include <QPainter>
#include <QPainterPath>
#include <QRegularExpression>
#include <QScrollArea>
#include <QScrollBar>
#include <QSignalBlocker>
#include <QTimer>
#include <QUrl>
#include <QVBoxLayout>

#include <cmath>

namespace {

QString lowerFirst(const QString& s)
{
    return s.isEmpty() ? s : s.at(0).toLower() + s.mid(1);
}

// "Today 09:02", "Yesterday 21:40", "24 Nov 21:40"
QString when(const QDateTime& at)
{
    if (!at.isValid())
        return QStringLiteral("Never");
    const QDateTime local = at.toLocalTime();
    const qint64 days = local.date().daysTo(QDate::currentDate());
    const QString time = local.toString(QStringLiteral("HH:mm"));
    if (days == 0)
        return QStringLiteral("Today %1").arg(time);
    if (days == 1)
        return QStringLiteral("Yesterday %1").arg(time);
    return QStringLiteral("%1 %2").arg(local.toString(QStringLiteral("d MMM")), time);
}

QString minutes(qint64 s)
{
    return Format::duration(s).remove(QRegularExpression(QStringLiteral(" \\d+ s$")));
}

}

// The hero card at the top of the column: the game's banner under a scrim, or with no banner a
// dither of its cover on the surface; the back link, then the game's logo over its banner, or its
// cover and title, and the play record. Switching games cross-fades from the last game's card.
class DetailsHero : public QWidget {
public:
    explicit DetailsHero(QWidget* parent = nullptr)
        : QWidget(parent)
        , m_cover(new CoverThumb(QSize(96, 144), this))
        , m_findArt(new Button(QStringLiteral("Find art"), Button::Variant::Ghost, Button::Size::Tiny, QStringLiteral("search"), this))
        , m_fade(new Tween(this, Motion::Slow, Motion::out()))
        , m_back(new Tween(this, Motion::Fast))
    {
        setFixedHeight(300);
        setMouseTracking(true);
        connect(&Theme::instance(), &Theme::changed, this, [this] {
            m_backdrop = {};
            update();
        });
    }
    Button* findArt() const { return m_findArt; }
    std::function<void()> onBack;

    void set(const QString& title, const QString& meta, const QPixmap& cover, const QPixmap& hero, const QPixmap& logo, bool canFindArt)
    {
        const bool switching = !m_title.isEmpty() && title != m_title && isVisible() && !Motion::reduced();
        if (switching) {
            m_previous = m_backdrop;
            m_fade->set(1);
        }
        if (hero.cacheKey() != m_hero.cacheKey() || (hero.isNull() && cover.cacheKey() != m_coverKey))
            m_backdrop = {};
        m_coverKey = cover.cacheKey();
        m_title = title;
        m_meta = meta;
        m_hero = hero;
        m_logo = logo;
        m_coverImage = cover.toImage();
        m_cover->setCover(cover, title);
        m_cover->setVisible(hero.isNull() || logo.isNull());
        m_findArt->setVisible(hero.isNull() && canFindArt);
        layoutChildren();
        if (switching)
            m_fade->to(0);
        update();
    }

protected:
    void resizeEvent(QResizeEvent*) override
    {
        m_backdrop = {};
        layoutChildren();
    }

    void mouseMoveEvent(QMouseEvent* e) override
    {
        const bool over = backRect().contains(e->position());
        if (over != (m_back->target() > 0.5)) {
            setCursor(over ? Qt::PointingHandCursor : Qt::ArrowCursor);
            m_back->to(over ? 1 : 0);
        }
    }
    void leaveEvent(QEvent*) override
    {
        unsetCursor();
        m_back->to(0);
    }
    void mouseReleaseEvent(QMouseEvent* e) override
    {
        if (e->button() == Qt::LeftButton && backRect().contains(e->position()) && onBack)
            onBack();
    }

    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        p.setRenderHint(QPainter::SmoothPixmapTransform);
        const QRectF r = QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5);
        QPainterPath card;
        card.addRoundedRect(r, Metrics::ShellRadius, Metrics::ShellRadius);
        const bool art = !m_hero.isNull();
        if (m_backdrop.isNull())
            m_backdrop = backdrop(c);
        p.drawPixmap(0, 0, m_backdrop);
        if (m_fade->value() > 0 && !m_previous.isNull() && m_previous.size() == m_backdrop.size()) {
            p.setOpacity(m_fade->value());
            p.drawPixmap(0, 0, m_previous);
            p.setOpacity(1);
        } else if (!m_fade->running()) {
            m_previous = {};
        }
        p.setPen(QPen(art ? QColor(255, 255, 255, 0x14) : c.border, 1));
        p.setBrush(Qt::NoBrush);
        p.drawPath(card);

        const qreal hover = m_back->value();
        const QColor back = art ? QColor(255, 255, 255, int(0xB8 + (0xFF - 0xB8) * hover)) : Motion::mix(c.text2, c.text, hover);
        if (hover > 0) {
            p.setPen(Qt::NoPen);
            QColor pill = art ? QColor(255, 255, 255, 0x1F) : c.hover;
            pill.setAlphaF(pill.alphaF() * hover);
            p.setBrush(pill);
            p.drawRoundedRect(backRect(), 7, 7);
        }
        Icon::paint(p, QRectF(28 - 3 * hover, 20, 14, 24), QStringLiteral("back"), back, 14);
        p.setFont(Theme::font(13, 500));
        p.setPen(back);
        p.drawText(QRectF(48, 20, 80, 24), Qt::AlignLeft | Qt::AlignVCenter, QStringLiteral("Library"));

        const bool logoLeads = art && !m_logo.isNull();
        const qreal x = logoLeads ? 28 : 24 + 96 + 20;
        const qreal textW = r.width() - x - 24;
        const QRectF titleRect(x, height() - 24 - 4 - 16 - 6 - 34, textW, 34);
        if (logoLeads) {
            const QRectF box(x, titleRect.bottom() - 116, qMin<qreal>(textW, 420), 116);
            const QSizeF fit = QSizeF(m_logo.size()).scaled(box.size(), Qt::KeepAspectRatio);
            p.drawPixmap(QRectF(box.left(), box.bottom() - fit.height(), fit.width(), fit.height()), m_logo, QRectF(m_logo.rect()));
        } else {
            const QFont tf = Theme::font(26, 600, -0.02);
            p.setFont(tf);
            p.setPen(art ? QColor(Qt::white) : c.text);
            p.drawText(titleRect, Qt::AlignLeft | Qt::AlignVCenter, QFontMetrics(tf).elidedText(m_title, Qt::ElideRight, int(textW)));
        }
        p.setFont(Theme::font(13));
        p.setPen(art ? QColor(255, 255, 255, 0xBF) : c.text2);
        p.drawText(QRectF(x, height() - 24 - 4 - 16, textW, 16), Qt::AlignLeft | Qt::AlignVCenter, m_meta);
    }

private:
    // The card's background at its size: the banner under its scrims, or the cover's dither on the
    // surface. Built once per game, size and theme.
    QPixmap backdrop(const Palette& c) const
    {
        const qreal dpr = devicePixelRatioF();
        QPixmap out(size() * dpr);
        out.setDevicePixelRatio(dpr);
        out.fill(Qt::transparent);
        QPainter p(&out);
        p.setRenderHint(QPainter::Antialiasing);
        p.setRenderHint(QPainter::SmoothPixmapTransform);
        const QRectF r = QRectF(rect()).adjusted(0.5, 0.5, -0.5, -0.5);
        QPainterPath card;
        card.addRoundedRect(r, Metrics::ShellRadius, Metrics::ShellRadius);
        p.setClipPath(card);
        if (!m_hero.isNull()) {
            p.fillRect(r, QColor(0x14, 0x14, 0x14));
            const QSizeF scaled = QSizeF(m_hero.size()).scaled(r.size(), Qt::KeepAspectRatioByExpanding);
            p.drawPixmap(QRectF(r.center().x() - scaled.width() / 2, r.top() + (r.height() - scaled.height()) * 0.42, scaled.width(), scaled.height()), m_hero, QRectF(m_hero.rect()));
            QLinearGradient across(r.topLeft(), r.topRight());
            across.setColorAt(0, QColor(0, 0, 0, 0xA0));
            across.setColorAt(0.45, QColor(0, 0, 0, 0x28));
            across.setColorAt(1, QColor(0, 0, 0, 0));
            p.fillRect(r, across);
            QLinearGradient up(r.bottomLeft(), r.topLeft());
            up.setColorAt(0, QColor(0, 0, 0, 0xC0));
            up.setColorAt(0.5, QColor(0, 0, 0, 0x18));
            up.setColorAt(1, QColor(0, 0, 0, 0x30));
            p.fillRect(r, up);
        } else {
            p.fillRect(r, c.surface);
            if (!m_coverImage.isNull()) {
                const qreal w = qMin<qreal>(r.width() * 0.5, 460);
                Dither::paint(p, QRectF(r.right() - w, r.top(), w, r.height()), m_coverImage, 0.6);
            }
        }
        return out;
    }

    QRectF backRect() const { return QRectF(18, 16, 96, 32); }
    void layoutChildren()
    {
        m_cover->move(24, height() - 24 - 144);
        m_cover->raise();
        const QSize s = m_findArt->sizeHint();
        m_findArt->setGeometry(width() - 16 - s.width(), 19, s.width(), s.height());
    }

    CoverThumb* m_cover;
    Button* m_findArt;
    Tween* m_fade;
    Tween* m_back;
    QString m_title;
    QString m_meta;
    QPixmap m_hero;
    QPixmap m_logo;
    QImage m_coverImage;
    qint64 m_coverKey = 0;
    QPixmap m_backdrop;
    QPixmap m_previous;
};

// A details shell: the title in the strip with optional trailing widgets, then 40 px label/value
// rows split by hairlines. The rows sit in one grid, so showing the page lays out one layout per
// card rather than several per row.
class InfoCard : public Shell {
public:
    InfoCard(const QString& title, const QString& icon)
        : Shell(title, icon)
        , m_grid(new QGridLayout)
        , m_trailing(new QHBoxLayout)
    {
        auto* trailing = new QWidget;
        m_trailing->setContentsMargins(0, 0, 0, 0);
        m_trailing->setSpacing(10);
        trailing->setLayout(m_trailing);
        addHeaderWidget(trailing);
        auto* rows = new QWidget;
        rows->setLayout(m_grid);
        m_grid->setContentsMargins(18, 0, 18, 0);
        m_grid->setHorizontalSpacing(12);
        m_grid->setVerticalSpacing(0);
        m_grid->setColumnStretch(1, 1);
        body()->addWidget(rows);
    }

    void setTrailing(const QList<QWidget*>& widgets)
    {
        while (QLayoutItem* item = m_trailing->takeAt(0)) {
            if (item->widget())
                item->widget()->deleteLater();
            delete item;
        }
        for (QWidget* w : widgets)
            m_trailing->addWidget(w);
    }

    // Rows are kept between refreshes. A refresh calls begin(), adds its rows in order and calls end():
    // a row whose label (and key) matches the row already in that place is updated in place, and from
    // the first mismatch on the rows are rebuilt. Building rows is what made switching games slow.
    void begin() { m_next = 0; }
    void end() { truncate(m_next); }

    // True when the custom row in this place has this label and key, so the caller keeps it as it is.
    bool reuse(const QString& label, const QString& key)
    {
        if (m_next >= m_entries.size() || m_entries[m_next].text || m_entries[m_next].label != label || m_entries[m_next].key != key)
            return false;
        ++m_next;
        return true;
    }

    // Returns the row's label, for a tooltip.
    QWidget* addRow(const QString& label, QWidget* value, QWidget* below = nullptr, const QString& key = {}, Qt::Alignment align = {})
    {
        truncate(m_next);
        return append({label, key, nullptr, nullptr, value, below, nullptr, Theme::Role::Text}, align);
    }

    // A heading across both columns above the rows that follow it; reuse(text, "#heading") keeps it.
    void addHeading(const QString& text)
    {
        truncate(m_next);
        append({text, QStringLiteral("#heading"), nullptr, nullptr, nullptr, nullptr, nullptr, Theme::Role::Text3, 0, true}, {});
    }

    void addText(const QString& label, const QString& value, Theme::Role role = Theme::Role::Text)
    {
        if (m_next < m_entries.size() && m_entries[m_next].text && m_entries[m_next].label == label) {
            Entry& e = m_entries[m_next++];
            e.text->setText(value);
            if (e.role != role) {
                e.text->setRole(role);
                e.role = role;
            }
            return;
        }
        truncate(m_next);
        auto* v = new Label(value, Label::Style::SmallMedium, role);
        v->setWordWrap(true);
        v->setTextInteractionFlags(Qt::TextSelectableByMouse);
        append({label, {}, nullptr, nullptr, v, nullptr, v, role}, {});
    }

private:
    class Hairline : public QWidget {
    public:
        Hairline() { setFixedHeight(1); }

    protected:
        void paintEvent(QPaintEvent*) override
        {
            QPainter p(this);
            p.fillRect(rect(), Theme::color(Theme::Role::Divider));
        }
    };

    struct Entry {
        QString label;
        QString key;
        QWidget* line;    // the hairline above the row; null on the first row
        QWidget* caption; // the label column
        QWidget* value;
        QWidget* below;   // a note under the value, in a grid row of its own; may be null
        Label* text;      // the value of a text row; null for a custom row
        Theme::Role role;
        int gridRow = 0;
        bool heading = false;
    };

    QWidget* append(Entry e, Qt::Alignment align)
    {
        e.gridRow = m_entries.isEmpty() ? 0 : m_entries.last().gridRow + (m_entries.last().below ? 2 : 1);
        auto* caption = new Label(e.label, e.heading ? Label::Style::CaptionMedium : Label::Style::Small, e.heading ? Theme::Role::Text3 : Theme::Role::Text2);
        caption->setWordWrap(true);
        e.caption = caption;
        m_grid->setRowMinimumHeight(e.gridRow, e.heading ? 34 : 42);
        if (!m_entries.isEmpty()) {
            e.line = new Hairline;
            m_grid->addWidget(e.line, e.gridRow, 0, 1, 2, Qt::AlignTop);
        }
        if (e.heading) {
            m_grid->addWidget(caption, e.gridRow, 0, 1, 2, Qt::AlignBottom);
            caption->setContentsMargins(0, 12, 0, 4);
        } else {
            caption->setFixedWidth(112);
            m_grid->addWidget(caption, e.gridRow, 0, Qt::AlignVCenter);
            m_grid->addWidget(e.value, e.gridRow, 1, align | Qt::AlignVCenter);
        }
        if (e.below) {
            e.below->setContentsMargins(0, 0, 0, 10);
            m_grid->setRowMinimumHeight(e.gridRow + 1, 0);
            m_grid->addWidget(e.below, e.gridRow + 1, 1);
        }
        // shown now rather than at the next event loop pass (QLayout's queued show), so a row added
        // to a card on screen is there as soon as the refresh that added it returns
        for (QWidget* w : {e.line, e.caption, e.value, e.below}) {
            if (w && !(w->isHidden() && w->testAttribute(Qt::WA_WState_ExplicitShowHide)))
                w->show();
        }
        m_entries.append(e);
        ++m_next;
        return caption;
    }

    void truncate(qsizetype n)
    {
        while (m_entries.size() > n) {
            const Entry e = m_entries.takeLast();
            for (QWidget* w : {e.line, e.caption, e.value, e.below}) {
                if (!w)
                    continue;
                m_grid->removeWidget(w);
                w->hide();
                w->deleteLater();
            }
            m_grid->setRowMinimumHeight(e.gridRow, 0);
        }
    }

    QGridLayout* m_grid;
    QHBoxLayout* m_trailing;
    QList<Entry> m_entries;
    qsizetype m_next = 0;
};

// The two card columns side by side, or stacked when the page is too narrow for both.
class TwoColumns : public QWidget {
public:
    TwoColumns()
        : m_box(new QBoxLayout(QBoxLayout::LeftToRight, this))
        , m_left(new QVBoxLayout)
        , m_right(new QVBoxLayout)
    {
        setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
        m_box->setContentsMargins(0, 0, 0, 0);
        m_box->setSpacing(16);
        m_left->setSpacing(16);
        m_right->setSpacing(16);
        m_box->addLayout(m_left, 1);
        m_box->addLayout(m_right, 1);
    }
    QVBoxLayout* left() const { return m_left; }
    QVBoxLayout* right() const { return m_right; }
    // The scroll area asks for this widget's minimum: report one column's, not both, so the page can
    // be narrower than two cards and resizeEvent() gets the chance to stack them.
    QSize minimumSizeHint() const override
    {
        const QSize one = m_box->direction() == QBoxLayout::LeftToRight
                              ? QSize(qMax(m_left->minimumSize().width(), m_right->minimumSize().width()), QWidget::minimumSizeHint().height())
                              : QWidget::minimumSizeHint();
        return one;
    }

protected:
    void resizeEvent(QResizeEvent* e) override
    {
        const int both = m_left->minimumSize().width() + m_box->spacing() + m_right->minimumSize().width();
        m_box->setDirection(e->size().width() >= both ? QBoxLayout::LeftToRight : QBoxLayout::TopToBottom);
        QWidget::resizeEvent(e);
    }

private:
    QBoxLayout* m_box;
    QVBoxLayout* m_left;
    QVBoxLayout* m_right;
};

GameDetailsPage::GameDetailsPage(Services& services, QWidget* parent)
    : QWidget(parent)
    , m_s(services)
    , m_hero(new DetailsHero)
    , m_primary(new Button(QStringLiteral("Play"), Button::Variant::Primary, Button::Size::Large, QStringLiteral("play")))
    , m_secondary(new Button(QStringLiteral("Warm up again"), Button::Variant::Secondary, Button::Size::Large, QStringLiteral("bolt")))
    , m_state(new Badge)
    , m_runsWith(new RunsWithSelector(services))
    , m_openFolder(new Button(QStringLiteral("Open folder"), Button::Variant::Ghost, Button::Size::Small, QStringLiteral("folder")))
    , m_more(new Button({}, Button::Variant::Ghost, Button::Size::Small, QStringLiteral("more")))
    , m_gameCard(new InfoCard(QStringLiteral("Game"), QStringLiteral("gamepad")))
    , m_cacheCard(new InfoCard(QStringLiteral("Shader cache"), QStringLiteral("bolt")))
    , m_runCard(new InfoCard(QStringLiteral("Last run"), QStringLiteral("clock")))
    , m_artCard(new ArtworkCard(services))
    , m_overrides(new InfoCard(QStringLiteral("Per-game overrides"), QStringLiteral("gear")))
    , m_overridesNote(new Label({}, Label::Style::Caption, Theme::Role::Text3))
    , m_profileCard(new InfoCard(QStringLiteral("Run profile"), QStringLiteral("runner")))
    , m_ownProfile(new Toggle)
    , m_profileEditor(new RunProfileEditor(12))
    , m_profileNote(new Label({}, Label::Style::Caption, Theme::Role::Text3))
{
    auto* v = new QVBoxLayout(this);
    v->setContentsMargins(0, 0, 0, 0);
    v->setSpacing(0);
    auto* scroll = m_scroll = new QScrollArea;
    scroll->setWidgetResizable(true);
    scroll->setFrameShape(QFrame::NoFrame);
    scroll->setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
    v->addWidget(scroll, 1);
    auto* inner = new QWidget;
    inner->setObjectName(QStringLiteral("scrollContents"));
    auto* centre = new QHBoxLayout(inner);
    centre->setContentsMargins(Metrics::PagePadding, 24, Metrics::PagePadding, 64);
    centre->setSpacing(0);
    auto* column = new QWidget;
    column->setMaximumWidth(Metrics::PageColumnWide);
    centre->addStretch(1);
    centre->addWidget(column, 1000);
    centre->addStretch(1);
    auto* col = new QVBoxLayout(column);
    col->setContentsMargins(0, 0, 0, 0);
    col->setSpacing(0);
    col->addWidget(m_hero);

    auto* bar = m_bar = new QWidget;
    bar->setFixedHeight(76);
    auto* bh = new QHBoxLayout(bar);
    bh->setContentsMargins(0, 0, 0, 0);
    bh->setSpacing(8);
    bh->addWidget(m_primary);
    bh->addWidget(m_secondary);
    m_gapAfterActions = new QSpacerItem(12, 0, QSizePolicy::Fixed, QSizePolicy::Minimum);
    bh->addItem(m_gapAfterActions);
    m_gameCard->setObjectName(QStringLiteral("gameCard"));
    m_cacheCard->setObjectName(QStringLiteral("cacheCard"));
    m_state->setObjectName(QStringLiteral("stateBadge"));
    bh->addWidget(m_state);
    bh->addStretch(1);
    bh->addWidget(m_runsWith);
    m_gapBeforeFolder = new QSpacerItem(4, 0, QSizePolicy::Fixed, QSizePolicy::Minimum);
    bh->addItem(m_gapBeforeFolder);
    bh->addWidget(m_openFolder);
    connect(m_runsWith, &RunsWithSelector::manageRunners, this, &GameDetailsPage::manageRunners);
    m_more->setToolTip(QStringLiteral("More"));
    bh->addWidget(m_more);
    col->addWidget(bar);

    auto* cols = new TwoColumns;
    cols->setObjectName(QStringLiteral("detailsColumns"));
    col->addWidget(cols);
    col->addStretch(1);
    QVBoxLayout* left = cols->left();
    left->addWidget(m_gameCard);
    left->addWidget(m_runCard);
    left->addWidget(m_artCard);
    left->addStretch(1);
    QVBoxLayout* right = cols->right();
    right->addWidget(m_cacheCard);
    m_cacheCard->setTrailing({new Label(QStringLiteral("Shared by all games"), Label::Style::Caption, Theme::Role::Text3)});
    m_overrides->setObjectName(QStringLiteral("overridesCard"));
    right->addWidget(m_overrides);
    m_overridesNote->setWordWrap(true);
    m_overridesNote->setContentsMargins(4, 0, 4, 0);
    right->addWidget(m_overridesNote);
    auto* own = new QWidget;
    auto* oh = new QHBoxLayout(own);
    oh->setContentsMargins(0, 0, 0, 0);
    oh->setSpacing(10);
    m_ownProfile->setObjectName(QStringLiteral("ownRunProfile"));
    oh->addWidget(m_ownProfile);
    auto* ownCaption = new Label(QStringLiteral("Use a custom run profile for this game"), Label::Style::Small);
    ownCaption->setWordWrap(true);
    oh->addWidget(ownCaption, 1);
    auto* profileBody = new QWidget;
    auto* pv = new QVBoxLayout(profileBody);
    pv->setContentsMargins(0, 0, 0, 0);
    pv->setSpacing(8);
    m_profileNote->setWordWrap(true);
    pv->addWidget(m_profileNote);
    pv->addWidget(m_profileEditor);
    m_profileCard->addRow(QStringLiteral("Custom profile"), own, profileBody);
    right->addWidget(m_profileCard);
    right->addStretch(1);
    scroll->setWidget(inner);

    m_hero->onBack = [this] { emit back(); };
    connect(m_hero->findArt(), &Button::clicked, this, [this] { m_s.covers.refresh(m_game); });
    connect(m_primary, &Button::clicked, this, [this] {
        if (m_primary->property("warmup").toBool())
            emit warmupRequested(m_game);
        else
            requestPlay();
    });
    connect(m_secondary, &Button::clicked, this, [this] {
        if (m_secondary->property("warmup").toBool())
            emit warmupRequested(m_game);
        else
            emit playRequested(m_game);
    });
    connect(m_openFolder, &Button::clicked, this, [this] { QDesktopServices::openUrl(QUrl::fromLocalFile(m_game.folder)); });
    connect(m_more, &Button::clicked, this, [this] {
        QMenu menu(this);
        const QString toml = Paths::xclToml(m_game.titleId());
        QAction* openToml = menu.addAction(QStringLiteral("Open xcl.toml"));
        openToml->setEnabled(QFileInfo::exists(toml));
        QAction* openLogs = menu.addAction(QStringLiteral("Open logs folder"));
        openLogs->setEnabled(QFileInfo(LaunchErrors::logsFolder(m_game)).isDir());
        QAction* findArt = nullptr;
        if (m_s.covers.canLookUp())
            findArt = menu.addAction(QStringLiteral("Refresh artwork"));
        menu.addSeparator();
        QAction* share = menu.addAction(QStringLiteral("Share settings..."));
        QAction* paste = menu.addAction(QStringLiteral("Paste settings code\tCtrl+Shift+V"));
        QAction* importFile = menu.addAction(QStringLiteral("Import settings file..."));
        QAction* chosen = menu.exec(m_more->mapToGlobal(QPoint(0, m_more->height() + 4)));
        if (chosen == share)
            SettingsShare::openForGame(window(), m_s, m_game.titleId());
        else if (chosen == paste)
            SettingsImport::fromClipboard(window(), m_s, m_game.titleId());
        else if (chosen == importFile)
            SettingsImport::chooseFile(window(), m_s, m_game.titleId());
        if (chosen == openToml)
            QDesktopServices::openUrl(QUrl::fromLocalFile(toml));
        else if (chosen == openLogs)
            QDesktopServices::openUrl(QUrl::fromLocalFile(LaunchErrors::logsFolder(m_game)));
        else if (chosen && chosen == findArt)
            m_s.covers.refresh(m_game);
    });
    connect(&m_s.gate, &ProcessGate::changed, this, &GameDetailsPage::refresh);
    connect(&m_s.runners, &RunnerManager::stateChanged, this, [this](const QString& id) {
        const RunnerSpec* runner = m_game.isValid() ? m_s.emulator.runnerFor(m_game) : nullptr;
        if (m_game.isValid() && (!runner || id == runner->id))
            refresh();
    });
    connect(&m_s.shaderCache, &ShaderCacheMonitor::changed, this, &GameDetailsPage::refresh);
    connect(&m_s.emulator, &EmulatorController::stateChanged, this, &GameDetailsPage::refresh);
    connect(&m_s.emulator, &EmulatorController::statsChanged, this, &GameDetailsPage::onStats);
    connect(&m_s.emulator, &EmulatorController::exited, this, &GameDetailsPage::onExit);
    connect(&m_s.emulator, &EmulatorController::coreSettingsChanged, this, [this] {
        if (m_game.isValid() && m_s.emulator.game().titleId() == m_game.titleId())
            refreshOverrides();
    });
    connect(&m_s.covers, &CoverArtService::artChanged, this, [this](const QString& id) {
        if (id == m_game.titleId())
            refresh();
    });
    connect(&m_s.settings, &AppSettings::changed, this, [this](const QString& key) {
        if (!m_game.isValid())
            return;
        if (key == QLatin1String(AppSettings::Key::RecentWarmups) || key == QLatin1String(AppSettings::Key::PlayStats)
            || key == QLatin1String(AppSettings::Key::SteamGridDbKey) || key == QLatin1String(AppSettings::Key::RunProfile)
            || key == QLatin1String(AppSettings::Key::GameOverrides))
            refresh();
        else if (key == QLatin1String(AppSettings::Key::DefaultDeviceType) || key == QLatin1String(AppSettings::Key::OverlayDefault)
                 || key == QLatin1String(AppSettings::Key::RunnerOptions) || key == QLatin1String(AppSettings::Key::CoreSettingsSchema))
            refreshOverrides();
    });
    connect(m_ownProfile, &Toggle::toggled, this, [this](bool on) {
        if (on)
            m_s.settings.setGameOverride(m_game.titleId(), QStringLiteral("runProfile"), m_s.settings.runProfile());
        else
            m_s.settings.clearGameOverride(m_game.titleId(), QStringLiteral("runProfile"));
    });
    connect(m_profileEditor, &RunProfileEditor::edited, this, [this](const QStringList& lines) {
        if (m_s.settings.gameRunProfile(m_game.titleId()))
            m_s.settings.setGameOverride(m_game.titleId(), QStringLiteral("runProfile"), lines);
    });
}

void GameDetailsPage::setGame(const Game& game)
{
    if (game.titleId() != m_game.titleId()) {
        m_scroll->verticalScrollBar()->setValue(0);
        m_overrideError.clear();
    }
    m_game = game;
    m_runsWith->setGame(game);
    refresh();
}

void GameDetailsPage::requestPlay()
{
    const Game g = m_game;
    LaunchErrors::confirmPlay(window(), m_s, g, [this, g] { emit playRequested(g); }, [this, g] { emit warmupRequested(g); });
}

void GameDetailsPage::onStats()
{
    const EmulatorController::State st = m_s.emulator.state();
    if (st != EmulatorController::State::Running && st != EmulatorController::State::Paused && st != EmulatorController::State::Booting)
        return;
    const QString id = m_s.emulator.game().titleId();
    if (id != m_runId) {
        m_runId = id;
        m_fpsSum = 0;
        m_fpsSamples = 0;
        m_stalls = 0;
        m_worstMs = 0;
        m_heldPeak = -1;
        m_freeMinMb = -1;
    }
    const EmulatorController::Stats s = m_s.emulator.stats();
    // statsChanged also fires for memory polls and the overlay: sum each protocol sample once
    if (s.sample != 0 && s.sample != m_lastSample) {
        m_lastSample = s.sample;
        if (st == EmulatorController::State::Running && s.fps) {
            m_fpsSum += *s.fps;
            ++m_fpsSamples;
        }
        if (s.stalls)
            m_stalls += *s.stalls;
    }
    if (s.worstMs)
        m_worstMs = qMax(m_worstMs, *s.worstMs);
    if (s.heldBytes > m_heldPeak)
        m_heldPeak = s.heldBytes;
    if (s.ramFreeMb && (m_freeMinMb < 0 || *s.ramFreeMb < m_freeMinMb))
        m_freeMinMb = *s.ramFreeMb;
}

void GameDetailsPage::onExit(const EmulatorController::ExitInfo& info)
{
    using K = EmulatorController::ExitInfo::Kind;
    const QString id = info.game.titleId();
    QString result;
    switch (info.kind) {
    case K::Stopped: result = info.killed ? QStringLiteral("Stopped by you (forced after 5 s)") : QStringLiteral("Stopped by you"); break;
    case K::TitleExit: result = QStringLiteral("The game exited"); break;
    case K::Crash: result = QStringLiteral("Crashed (exit code %1)").arg(Format::exitCode(info.exitCode)); break;
    case K::DeviceRemoved: result = QStringLiteral("GPU device removed"); break;
    case K::Error: result = QStringLiteral("Couldn't start"); break;
    }
    QVariantMap run{
        {QStringLiteral("result"), result},
        {QStringLiteral("at"), info.at.toUTC().toString(Qt::ISODate)},
        {QStringLiteral("seconds"), info.playedSeconds},
    };
    if (id == m_runId) {
        if (m_fpsSamples > 0)
            run.insert(QStringLiteral("fpsAverage"), m_fpsSum / m_fpsSamples);
        if (m_fpsSamples > 0 || m_stalls > 0)
            run.insert(QStringLiteral("stalls"), m_stalls);
        if (m_heldPeak > 0)
            run.insert(QStringLiteral("heldPeakBytes"), m_heldPeak);
        if (m_freeMinMb >= 0)
            run.insert(QStringLiteral("freeMinMb"), m_freeMinMb);
    }
    m_runId.clear();
    m_s.settings.setLastRun(id, run);
}

void GameDetailsPage::refresh()
{
    if (!m_game.isValid())
        return;
    const Game& g = m_game;
    const QString id = g.titleId();
    const qint64 played = m_s.settings.playSeconds(id);
    const QDateTime last = m_s.settings.lastPlayed(id);
    QStringList meta;
    if (!g.publisher.isEmpty())
        meta << g.publisher;
    if (played > 0)
        meta << QStringLiteral("%1 played").arg(Format::playTime(played)) << QStringLiteral("last played %1").arg(lowerFirst(Format::ago(last)));
    else
        meta << QStringLiteral("Not played");
    m_hero->set(g.title(), meta.join(QStringLiteral(" · ")), m_s.art(id, CoverCache::Kind::Grid), m_s.art(id, CoverCache::Kind::Hero),
                m_s.art(id, CoverCache::Kind::Logo), m_s.covers.canLookUp());
    m_artCard->setGame(g);

    // actions and the shader state
    const QList<WarmupRun> recent = m_s.settings.recentWarmups();
    const ShaderCacheInfo& cache = m_s.shaderCache.snapshot();
    const TitleShaderState state = shownShaderState(m_s.settings, id, recent, cache);
    std::optional<WarmupRun> lastWarmup;
    for (const WarmupRun& r : recent) {
        if (r.titleId == id) {
            lastWarmup = r;
            break;
        }
    }
    const bool playingThis = m_s.emulator.isActive() && m_s.emulator.game().titleId() == id;
    const bool cold = LaunchErrors::shadersCold(m_s, g);
    m_primary->setProperty("warmup", cold && !playingThis);
    m_secondary->setProperty("warmup", !cold || playingThis);
    if (playingThis) {
        m_primary->setText(QStringLiteral("Return to game"));
        m_primary->setIconName(QStringLiteral("play"));
    } else if (cold) {
        m_primary->setText(QStringLiteral("Warm up"));
        m_primary->setIconName(QStringLiteral("bolt"));
        m_secondary->setText(QStringLiteral("Play anyway"));
        m_secondary->setIconName(QStringLiteral("play"));
    } else {
        m_primary->setText(QStringLiteral("Play"));
        m_primary->setIconName(QStringLiteral("play"));
        m_secondary->setText(state == TitleShaderState::Ready ? QStringLiteral("Warm up again") : QStringLiteral("Warm up"));
        m_secondary->setIconName(QStringLiteral("bolt"));
    }
    m_secondary->setVisible(!playingThis && m_s.settings.xsemuWarmup());
    const RunnerSpec* runner = m_s.emulator.runnerFor(g);
    // the bar has one line: the runner's name lives in the tooltip, not in the button (a long
    // VIctory (DexNom) label pushed the badge and the runs-with picker out of the window)
    if (!runner) {
        m_secondary->setVisible(false);
    } else if (!runner->speaksCoreProtocol()) {
        m_secondary->setText(QStringLiteral("Pre-cache"));
        m_secondary->setIconName(QStringLiteral("bolt"));
        m_secondary->setVisible(!playingThis && !runner->precache.isEmpty());
    }
    QString stateText;
    QString stateDetail; // what the short bar badge means, for its tooltip
    QString cacheState;
    Theme::Tone tone = Theme::Tone::Neutral;
    Theme::Role cacheRole = Theme::Role::Text2;
    switch (state) {
    case TitleShaderState::Ready: stateText = QStringLiteral("Shaders ready"); cacheState = QStringLiteral("Ready"); tone = Theme::Tone::Success; cacheRole = Theme::Role::Success; break;
    case TitleShaderState::NeverWarmed: stateText = QStringLiteral("Never warmed up"); cacheState = QStringLiteral("Empty"); cacheRole = Theme::Role::Text3; break;
    case TitleShaderState::LastRunIncomplete: stateText = QStringLiteral("Warm-up needed"); cacheState = QStringLiteral("Last warm-up stopped part way"); tone = Theme::Tone::Warning; cacheRole = Theme::Role::Warning; break;
    case TitleShaderState::LastRunFailed: stateText = QStringLiteral("Warm-up failed"); cacheState = QStringLiteral("Last warm-up failed"); tone = Theme::Tone::Danger; cacheRole = Theme::Role::Danger; break;
    case TitleShaderState::ProfileChanged: stateText = QStringLiteral("Warm-up needed"); cacheState = QStringLiteral("Run profile changed since the last warm-up"); tone = Theme::Tone::Warning; cacheRole = Theme::Role::Warning; break;
    case TitleShaderState::Unknown:
        if (m_s.settings.xsemuWarmup()) {
            stateText = QStringLiteral("Not warmed up here");
            cacheState = QStringLiteral("Not warmed up from this launcher");
        } else {
            cacheState = QStringLiteral("Built while the game runs");
        }
        break;
    }
    if (!runner) {
        stateText = QStringLiteral("No runner");
        stateDetail = QStringLiteral("Pick a runner for this game in Runs with.");
        tone = Theme::Tone::Warning;
    } else if (!runner->speaksCoreProtocol()) {
        std::optional<WarmupRun> pre;
        for (const WarmupRun& r : recent) {
            if (r.titleId == id && r.runnerId == runner->id) {
                pre = r;
                break;
            }
        }
        const RunnerManager::State installState = m_s.runners.status(runner->id).state;
        if (installState == RunnerManager::State::Installing) {
            stateText = QStringLiteral("Installing %1").arg(runner->name);
            tone = Theme::Tone::Accent;
        } else if (installState == RunnerManager::State::Failed) {
            stateText = QStringLiteral("%1 install failed").arg(runner->name);
            tone = Theme::Tone::Danger;
        } else if (!m_s.runners.isRunnable(runner->id)) {
            stateText = QStringLiteral("%1 not installed").arg(runner->name);
            tone = Theme::Tone::Warning;
        } else if (!runner->supportsPrecache()) {
            // the runner declares no shader pre-cache: say so in the summary badge and in the cache
            // card's State row rather than leaving unexplained gaps where XSEmu Core shows its own
            // warm-up state
            stateText = QStringLiteral("Precaching unsupported");
            cacheState = QStringLiteral("Precaching unsupported");
            tone = Theme::Tone::Neutral;
            cacheRole = Theme::Role::Text3;
        } else if (pre && pre->result == WarmupRun::Result::Finished && pre->total > 0) {
            stateText = QStringLiteral("Cache ready");
            stateDetail = QStringLiteral("%1 cache ready").arg(runner->name);
            tone = Theme::Tone::Success;
        } else if (pre && pre->result == WarmupRun::Result::Failed) {
            stateText = QStringLiteral("Pre-cache failed");
            stateDetail = QStringLiteral("%1 pre-cache failed").arg(runner->name);
            tone = Theme::Tone::Danger;
        } else {
            stateText = QStringLiteral("Not pre-cached");
            stateDetail = QStringLiteral("%1 keeps its own cache; run Pre-cache to build it.").arg(runner->name);
            tone = Theme::Tone::Neutral;
        }
    }
    // an older emulator build, or another emulator (or job) holding the PC: Play and Warm-up wait, saying why
    // shown from the gate's last look and the emulator's kept answer, so a refresh starts no process;
    // Play and Warm-up check again before they start anything
    QString heldReason;
    bool tooOld = false;
    if (!playingThis && m_s.gate.isFree()) {
        if (const ProcessGate::External& other = m_s.gate.lastExternal(); other.busy()) {
            heldReason = other.reason();
        } else if (runner && runner->speaksCoreProtocol()) {
            const EmulatorBuild build = EmulatorBuild::cached(m_s.settings.emulatorPath());
            tooOld = build.found && !build.capable;
            if (tooOld)
                heldReason = build.problem();
        }
    }
    const bool held = !heldReason.isEmpty();
    for (Button* b : {m_primary, m_secondary})
        b->setEnabled(!held);
    m_primary->setToolTip(held ? heldReason : QString());
    m_secondary->setToolTip(held ? heldReason
                          : !runner || runner->speaksCoreProtocol() ? QString()
                                                        : QStringLiteral("Pre-cache with %1").arg(runner->name));
    if (held) {
        stateText = tooOld ? QStringLiteral("XSEmu Core build too old") : QStringLiteral("Emulator busy");
        tone = tooOld ? Theme::Tone::Danger : Theme::Tone::Warning;
    }
    m_state->setText(stateText);
    // below the compact width the bar drops the badge: the Shader cache card says the same thing
    applyBarStage(m_barStage); // the badge's text just changed, so its room did too
    m_state->setToolTip(!heldReason.isEmpty() ? heldReason
                          : !stateDetail.isEmpty() ? stateDetail
                          : runner && !runner->speaksCoreProtocol() && !runner->supportsPrecache() ? runner->precacheUnsupportedReason()
                                                                             : QString());
    m_state->setTone(tone);

    // GAME
    m_gameCard->begin();
    m_gameCard->addText(QStringLiteral("Version"), g.version.isEmpty() ? QStringLiteral("Unknown") : g.version);
    m_gameCard->addText(QStringLiteral("Publisher"), g.publisher.isEmpty() ? QStringLiteral("Unknown") : g.publisher);
    m_gameCard->addText(QStringLiteral("Install size"), g.sizeBytes < 0 ? QStringLiteral("Not measured") : Format::bytes(g.sizeBytes));
    if (!m_gameCard->reuse(QStringLiteral("Folder"), {})) {
        auto* box = new QWidget;
        auto* h = new QHBoxLayout(box);
        h->setContentsMargins(0, 0, 0, 0);
        h->setSpacing(8);
        m_folderPath = new ElidedLabel({}, Label::Style::Mono, Theme::Role::Text);
        m_folderPath->setFont(Theme::mono(12));
        h->addWidget(m_folderPath, 1);
        auto* show = new Button(QStringLiteral("Show"), Button::Variant::Ghost, Button::Size::Tiny);
        connect(show, &Button::clicked, this, [this] { QDesktopServices::openUrl(QUrl::fromLocalFile(m_game.folder)); });
        h->addWidget(show);
        m_gameCard->addRow(QStringLiteral("Folder"), box);
    }
    m_folderPath->setFullText(QDir::toNativeSeparators(g.folder));
    m_gameCard->end();

    // SHADER CACHE (machine-wide; per title only what this launcher's warm-ups recorded)
    m_cacheCard->begin();
    m_cacheCard->addText(QStringLiteral("State"), cacheState, cacheRole);
    if (lastWarmup && lastWarmup->total > 0)
        m_cacheCard->addText(QStringLiteral("Pipelines"), QStringLiteral("%1 of %2 built · %3 failed")
                                                              .arg(Format::count(lastWarmup->done - lastWarmup->failed), Format::count(lastWarmup->total), Format::count(lastWarmup->failed)));
    else
        m_cacheCard->addText(QStringLiteral("Pipelines"), cache.pipelines >= 0 ? QStringLiteral("%1 recorded on this PC").arg(Format::count(cache.pipelines)) : QStringLiteral("0 cached"));
    m_cacheCard->addText(QStringLiteral("Last warm-up"), lastWarmup ? QStringLiteral("%1 · %2").arg(when(lastWarmup->finishedAt), lastWarmup->tookS >= 60 ? minutes(qint64(lastWarmup->tookS)) : Format::shortDuration(lastWarmup->tookS))
                                                                   : QStringLiteral("Never"));
    m_cacheCard->end();

    // LAST RUN
    m_runCard->begin();
    const QVariantMap run = m_s.settings.lastRun(id);
    const QString log = QFileInfo::exists(Paths::xclLog(id)) ? Paths::xclLog(id) : QString();
    if (log != m_runLog) {
        m_runLog = log;
        QList<QWidget*> trailing;
        if (!log.isEmpty()) {
            auto* open = new Button(QStringLiteral("Open log"), Button::Variant::Link, Button::Size::Tiny);
            connect(open, &Button::clicked, this, [log] { QDesktopServices::openUrl(QUrl::fromLocalFile(log)); });
            trailing << open;
        }
        m_runCard->setTrailing(trailing);
    }
    if (run.isEmpty()) {
        m_runCard->addText(QStringLiteral("Result"), played > 0 ? QStringLiteral("Not recorded") : QStringLiteral("Not played yet"), Theme::Role::Text3);
    } else {
        m_runCard->addText(QStringLiteral("Result"), run.value(QStringLiteral("result")).toString());
        const QDateTime at = QDateTime::fromString(run.value(QStringLiteral("at")).toString(), Qt::ISODate);
        const qint64 secs = run.value(QStringLiteral("seconds")).toLongLong();
        m_runCard->addText(QStringLiteral("When"), secs > 0 ? QStringLiteral("%1 · ran %2").arg(when(at), minutes(secs)) : when(at));
        if (run.contains(QStringLiteral("fpsAverage"))) {
            const qint64 stalls = run.value(QStringLiteral("stalls")).toLongLong();
            m_runCard->addText(QStringLiteral("Frame rate"), QStringLiteral("%1 fps average · %2")
                                                                 .arg(qRound(run.value(QStringLiteral("fpsAverage")).toDouble()))
                                                                 .arg(stalls == 1 ? QStringLiteral("1 stall over 100 ms") : QStringLiteral("%1 stalls over 100 ms").arg(stalls)));
        }
        QStringList ram;
        if (run.contains(QStringLiteral("heldPeakBytes")))
            ram << QStringLiteral("%1 held").arg(Format::gigabytes(run.value(QStringLiteral("heldPeakBytes")).toLongLong()));
        if (run.contains(QStringLiteral("freeMinMb")))
            ram << QStringLiteral("%1 free at lowest").arg(Format::gigabytesFromMb(run.value(QStringLiteral("freeMinMb")).toLongLong()));
        if (!ram.isEmpty())
            m_runCard->addText(QStringLiteral("Peak RAM"), ram.join(QStringLiteral(" · ")));
    }
    m_runCard->end();

    refreshOverrides();
    refreshRunProfile();
}

void GameDetailsPage::resizeEvent(QResizeEvent* event)
{
    QWidget::resizeEvent(event);
    // The bar keeps one line and nothing clips, whatever the font metrics: each control on it gives
    // up its label for its icon in turn until the bar's own minimum fits the width the page has, and
    // gets the labels back when there is room. The runs-with picker is the thing that needs the room.
    const int budget = qMin(width() - 2 * Metrics::PagePadding, Metrics::PageColumnWide);
    int stage = 0;
    applyBarStage(0);
    while (stage < 4 && m_bar->layout()->minimumSize().width() > budget)
        applyBarStage(++stage);
}

void GameDetailsPage::applyBarStage(int stage)
{
    m_barStage = stage;
    m_openFolder->setCompact(stage >= 1);
    m_secondary->setCompact(stage >= 2);
    m_bar->layout()->setSpacing(stage >= 3 ? 4 : 8);
    m_gapAfterActions->changeSize(stage >= 4 ? 0 : 12, 0, QSizePolicy::Fixed, QSizePolicy::Minimum);
    m_gapBeforeFolder->changeSize(stage >= 4 ? 0 : 4, 0, QSizePolicy::Fixed, QSizePolicy::Minimum);
    // The state badge is the page's summary of the game, so it goes only on a page narrow enough
    // that the bar cannot hold it — its own rule, not one of the stages above.
    m_state->setVisible(!m_state->text().isEmpty() && width() >= 900);
    m_bar->layout()->invalidate();
    m_bar->layout()->activate();
}

void GameDetailsPage::refreshRunProfile()
{
    if (!m_game.isValid())
        return;
    const std::optional<QStringList> own = m_s.settings.gameRunProfile(m_game.titleId());
    {
        const QSignalBlocker quiet(m_ownProfile);
        m_ownProfile->setChecked(own.has_value());
    }
    m_profileEditor->setVisible(own.has_value());
    if (own)
        m_profileEditor->setLines(*own);
    const qsizetype global = m_s.settings.runProfile().size();
    const RunnerSpec* runner = m_s.emulator.runnerFor(m_game);
    const QString applies = own ? QStringLiteral("Play and Warm-up for %1 use this profile instead of the one in Settings.").arg(m_game.title())
                                : QStringLiteral("Play and Warm-up use the profile in Settings, Run profile (%1).")
                                      .arg(global == 1 ? QStringLiteral("1 variable") : QStringLiteral("%1 variables").arg(global));
    m_profileNote->setText(runner && runner->speaksCoreProtocol() ? applies : applies + QStringLiteral(" Runners keep their own environment, so it does not apply to them."));
}

namespace {

QString overrideObjectName(const GameOverrides::Row& row)
{
    switch (row.kind) {
    case GameOverrides::Kind::RunnerSetting: return QStringLiteral("runnerSetting-") + row.key;
    case GameOverrides::Kind::RunnerOption: return QStringLiteral("runnerOption-") + row.key.section(QLatin1Char('/'), 2);
    case GameOverrides::Kind::Core: return QStringLiteral("coreSetting-") + row.key;
    case GameOverrides::Kind::Console:
    case GameOverrides::Kind::Launcher: break;
    }
    return QStringLiteral("override-") + row.key;
}

QString numberText(const QVariant& value, bool integer)
{
    if (!value.isValid())
        return {};
    return integer ? QString::number(value.toLongLong()) : QString::number(value.toDouble());
}

}

// The card's rows come from GameOverrides::rows for the game's runner; a refresh sets each control's
// labels and choice.
void GameDetailsPage::refreshOverrides()
{
    if (!m_game.isValid())
        return;
    using GameOverrides::Kind;
    const QString id = m_game.titleId();
    const RunnerSpec* runner = m_s.emulator.runnerFor(m_game);
    const QList<GameOverrides::Row> rows = GameOverrides::rows(m_s.settings, id, runner);

    // rows are kept while they stay the same from the top (InfoCard::reuse); from the first one that
    // changed on, they are built again
    Label* const consoleNote = m_consoleNote;
    Label* const presetNote = m_presetNote;
    m_consoleNote = nullptr;
    m_presetNote = nullptr;
    QList<QWidget*> controls;
    m_overrides->begin();
    QString group;
    for (int i = 0; i < rows.size(); ++i) {
        const GameOverrides::Row& row = rows[i];
        if (!row.group.isEmpty() && row.group != group && !m_overrides->reuse(row.group, QStringLiteral("#heading")))
            m_overrides->addHeading(row.group);
        group = row.group;
        const QString rowKey = row.key + (row.isNumber ? QStringLiteral("#number") : QString());
        const bool isConsole = row.kind == Kind::Console;
        const bool isPreset = row.key == QLatin1String("qualityPreset");
        if (i < m_overrideControls.size() && m_overrides->reuse(row.label, rowKey)) {
            controls << m_overrideControls[i];
            if (isConsole)
                m_consoleNote = consoleNote;
            if (isPreset)
                m_presetNote = presetNote;
            continue;
        }
        QWidget* control = nullptr;
        if (row.isNumber) {
            auto* field = new QLineEdit;
            field->setProperty("framed", true);
            field->setFixedWidth(170);
            connect(field, &QLineEdit::editingFinished, this, [this, i, field] {
                const QString text = field->text().trimmed();
                bool ok = true;
                const double n = QLocale::c().toDouble(text, &ok);
                if (text.isEmpty())
                    chooseOverride(i, {});
                else if (ok)
                    chooseOverride(i, n);
                else
                    QTimer::singleShot(0, this, &GameDetailsPage::refreshOverrides);
            });
            control = field;
        } else {
            auto* seg = new SegmentedControl(row.labels);
            connect(seg, &SegmentedControl::currentChanged, this, [this, i](int index) {
                if (i < m_overrideRows.size() && index >= 0 && index < m_overrideRows[i].values.size())
                    chooseOverride(i, QVariant(m_overrideRows[i].values[index]));
            });
            control = seg;
        }
        control->setObjectName(overrideObjectName(row));
        control->setToolTip(row.help);
        Label* note = nullptr;
        if (isConsole || isPreset) {
            note = new Label({}, Label::Style::Caption, Theme::Role::Text3);
            note->setWordWrap(true);
            (isConsole ? m_consoleNote : m_presetNote) = note;
        }
        m_overrides->addRow(row.label, control, note, rowKey, Qt::AlignLeft)->setToolTip(row.help);
        controls << control;
    }
    m_overrides->end();
    m_overrideControls = controls;
    m_overrideRows = rows;

    int count = 0;
    for (int i = 0; i < rows.size() && i < m_overrideControls.size(); ++i) {
        const GameOverrides::Row& row = rows[i];
        count += row.overridden() ? 1 : 0;
        if (auto* field = qobject_cast<QLineEdit*>(m_overrideControls[i])) {
            field->setPlaceholderText(row.numberDefault);
            if (!field->hasFocus())
                field->setText(numberText(row.number, row.integer));
            continue;
        }
        auto* seg = static_cast<SegmentedControl*>(m_overrideControls[i]);
        const QSignalBlocker quiet(seg);
        if (seg->items() != row.labels)
            seg->setItems(row.labels);
        seg->setCurrentIndex(row.current);
        seg->setEnabled(row.enabled);
        if (row.kind == Kind::Console) {
            const bool pinned = runner && runner->pinsConsole();
            const int pinnedIndex = pinned ? int(row.values.indexOf(QVariant(runner->consoleOnly))) : -1;
            for (int v = 0; v < row.values.size(); ++v)
                seg->setItemEnabled(v, !pinned || v == pinnedIndex);
            if (pinned && pinnedIndex > 0)
                seg->setCurrentIndex(pinnedIndex);
            m_consoleNote->setText(pinned ? QStringLiteral("%1 supports %2 only, so this game always starts as %2.")
                                                .arg(runner->name, LaunchConfig::consoleLabel(runner->consoleOnly))
                                          : QString());
            m_consoleNote->setVisible(pinned);
        }
    }

    if (m_presetNote && !GraphicsPreset::supported()) {
        m_presetNote->setText(QStringLiteral("Not in this XSEmu Core build yet"));
    } else if (m_presetNote) {
        if (const GraphicsPreset::Preset* preset = GraphicsPreset::find(m_s.settings.gameOverrides(id).value(QStringLiteral("qualityPreset")).toString()))
            m_presetNote->setText(QStringLiteral("XCL_UPSCALER=dlss · XCL_DLSS_MODE=%1 · title memory %2 MB").arg(preset->dlssMode).arg(preset->titleMemoryMb));
        else
            m_presetNote->setText(QStringLiteral("XCL_UPSCALER and XCL_DLSS_MODE unset"));
    }

    if (!m_overrideCount) {
        m_overrideCount = new Label({}, Label::Style::Caption, Theme::Role::Text3);
        m_overrideReset = new Button(QStringLiteral("Use defaults"), Button::Variant::Link, Button::Size::Tiny);
        connect(m_overrideReset, &Button::clicked, this, [this] {
            // a choice stored refreshes the card, which replaces m_overrideRows: walk a copy
            const QList<GameOverrides::Row> shown = m_overrideRows;
            QStringList failed;
            for (const GameOverrides::Row& row : shown) {
                if (row.overridden() && !GameOverrides::choose(m_s.settings, m_game.titleId(), row, {}))
                    failed << row.label;
            }
            m_overrideError = failed.isEmpty() ? QString()
                                               : QStringLiteral("Could not reset %1 in %2.")
                                                     .arg(failed.join(QStringLiteral(", ")), QDir::toNativeSeparators(Paths::coreSettingsToml(m_game.titleId())));
            QTimer::singleShot(0, this, &GameDetailsPage::refreshOverrides);
        });
        m_overrides->setTrailing({m_overrideCount, m_overrideReset});
    }
    m_overrideCount->setText(count == 0 ? QStringLiteral("None") : count == 1 ? QStringLiteral("1 override") : QStringLiteral("%1 overrides").arg(count));
    m_overrideReset->setVisible(count > 0);

    const bool playingThis = m_s.emulator.isActive() && m_s.emulator.game().titleId() == id;
    QString note;
    if (playingThis)
        note = QStringLiteral("Changes apply the next time %1 starts.").arg(m_game.title());
    else if (runner && runner->speaksCoreProtocol())
        note = QStringLiteral("These choices apply when the game starts. The XSEmu Core reads its settings from %1, where changes made in F3 land too; Default leaves a setting at the Core's own value. The console goes there as console.profile.%2")
                   .arg(QDir::toNativeSeparators(Paths::coreSettingsToml(id)),
                        m_s.settings.coreSettingsSchema().isEmpty() ? QStringLiteral(" The Core's other settings show here once it has started a game.") : QString());
    else if (runner && (!runner->options.isEmpty() || !runner->settings.isEmpty()))
        note = QStringLiteral("%1 gets the console and these choices when the game starts. Default is %1's own value, or for a switch its setting on the Runners page.").arg(runner->name);
    else if (runner)
        note = QStringLiteral("%1 gets the console when the game starts; it has no other choices to make per game.").arg(runner->name);
    else
        note = QStringLiteral("Pick a runner for this game to start it; the runner gets the console when the game starts.");
    m_overridesNote->setText(m_overrideError.isEmpty() ? note : m_overrideError + QLatin1Char(' ') + note);
}

void GameDetailsPage::chooseOverride(int index, const QVariant& value)
{
    if (index < 0 || index >= m_overrideRows.size() || !m_game.isValid())
        return;
    const GameOverrides::Row row = m_overrideRows[index]; // storing it refreshes the card
    if (GameOverrides::choose(m_s.settings, m_game.titleId(), row, value)) {
        m_overrideError.clear();
    } else {
        m_overrideError = QStringLiteral("Could not save %1 to %2.").arg(row.label, QDir::toNativeSeparators(Paths::coreSettingsToml(m_game.titleId())));
        if (index < m_overrideControls.size())
            m_overrideControls[index]->clearFocus(); // so the refresh puts the stored value back in a field
    }
    QTimer::singleShot(0, this, &GameDetailsPage::refreshOverrides);
}
