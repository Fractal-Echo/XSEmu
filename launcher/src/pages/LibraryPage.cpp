#include "LibraryPage.h"

#include "PageScaffold.h"
#include "app/Services.h"
#include "core/Format.h"
#include "core/ShaderCacheInfo.h"
#include "shell/LaunchErrors.h"
#include "widgets/Badge.h"
#include "widgets/Button.h"
#include "widgets/Card.h"
#include "widgets/GameHero.h"
#include "widgets/Motion.h"
#include "widgets/Shell.h"
#include "widgets/CoverThumb.h"
#include "widgets/CoverTile.h"
#include "widgets/Icon.h"
#include "widgets/PageHeader.h"
#include "widgets/SearchBox.h"
#include "widgets/Text.h"

#include <QAbstractButton>
#include <QDir>
#include <QDragEnterEvent>
#include <QFileInfo>
#include <QGridLayout>
#include <QHBoxLayout>
#include <QLinearGradient>
#include <QMenu>
#include <QMimeData>
#include <QPainter>
#include <QPainterPath>
#include <QVBoxLayout>

#include <algorithm>

namespace {

constexpr int kTileGap = 24 - 2 * CoverTile::Ring; // 24 px between the art
constexpr int kInset = CoverTile::Ring;            // the grid's tiles carry their ring; everything else is inset by it

struct TileStatus {
    QString text;
    Theme::Tone tone = Theme::Tone::Neutral;
};

TileStatus shaderStatus(TitleShaderState state)
{
    switch (state) {
    case TitleShaderState::Ready: return {QStringLiteral("Shaders ready"), Theme::Tone::Success};
    case TitleShaderState::NeverWarmed: return {QStringLiteral("Never warmed up"), Theme::Tone::Neutral};
    case TitleShaderState::LastRunIncomplete:
    case TitleShaderState::ProfileChanged: return {QStringLiteral("Warm-up needed"), Theme::Tone::Warning};
    case TitleShaderState::LastRunFailed: return {QStringLiteral("Warm-up failed"), Theme::Tone::Danger};
    case TitleShaderState::Unknown: break;
    }
    return {};
}

// A word-wrapped label of a fixed width, centred (heightForWidth needs it outside an aligned item).
QHBoxLayout* centred(QWidget* w)
{
    auto* h = new QHBoxLayout;
    h->setContentsMargins(0, 0, 0, 0);
    h->addStretch(1);
    h->addWidget(w);
    h->addStretch(1);
    return h;
}

QString sentenceCase(const QString& s)
{
    return s.isEmpty() ? s : s.at(0).toLower() + s.mid(1);
}

QStringList droppedFolders(const QMimeData* mime)
{
    QStringList out;
    if (!mime || !mime->hasUrls())
        return out;
    for (const QUrl& url : mime->urls()) {
        if (url.isLocalFile() && QFileInfo(url.toLocalFile()).isDir())
            out << QDir::cleanPath(url.toLocalFile());
    }
    return out;
}

}

// "Jump back in": the game played last as a shell, its shader state as the strip's chip.
class JumpBackHero : public Shell {
public:
    JumpBackHero()
        : Shell(QStringLiteral("Jump back in"), QStringLiteral("clock-bold"))
        , m_hero(new GameHero(QSize(56, 70)))
        , m_status(new Badge({}, Theme::Tone::Neutral, Badge::Kind::Chip))
        , m_play(new Button(QStringLiteral("Play"), Button::Variant::Primary, Button::Size::Small, QStringLiteral("play-bold")))
        , m_details(new Button(QStringLiteral("Details"), Button::Variant::Secondary, Button::Size::Small))
    {
        setObjectName(QStringLiteral("jumpBackIn"));
        addHeaderWidget(m_status);
        body()->addWidget(m_hero);
        m_hero->addAction(m_details);
        m_hero->addAction(m_play);
    }
    Button* play() const { return m_play; }
    Button* details() const { return m_details; }

    void set(const QString& title, const QString& meta, const QPixmap& cover, const QPixmap& art, const QString& status, Theme::Tone tone)
    {
        m_hero->setGame(title, cover, art);
        m_hero->setLine(meta);
        m_status->setText(status);
        m_status->setTone(tone);
        m_status->setVisible(!status.isEmpty());
    }

private:
    GameHero* m_hero;
    Badge* m_status;
    Button* m_play;
    Button* m_details;
};

// "Recently played ⌄": the sort menu on the right of ALL GAMES.
class SortButton : public QAbstractButton {
public:
    SortButton()
        : m_hover(new Tween(this))
    {
        setCursor(Qt::PointingHandCursor);
        setFocusPolicy(Qt::TabFocus);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }
    QSize sizeHint() const override
    {
        return {8 + QFontMetrics(Theme::font(12)).horizontalAdvance(text()) + 6 + 12 + 8, 24};
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        const qreal h = m_hover->value();
        p.setPen(Qt::NoPen);
        p.setBrush(Motion::mix(c.sunken, c.raised, h));
        p.drawRoundedRect(QRectF(rect()), 7, 7);
        const QFont f = Theme::font(12);
        p.setFont(f);
        const QColor fg = Motion::mix(c.text2, c.text, h);
        p.setPen(fg);
        const int w = QFontMetrics(f).horizontalAdvance(text());
        p.drawText(QRectF(8, 0, w, height()), Qt::AlignLeft | Qt::AlignVCenter, text());
        Icon::paint(p, QRectF(8 + w + 6, (height() - 12) / 2.0, 12, 12), QStringLiteral("chevron-down"), fg, 12);
    }
    void enterEvent(QEnterEvent* e) override
    {
        m_hover->to(1);
        QAbstractButton::enterEvent(e);
    }
    void leaveEvent(QEvent* e) override
    {
        m_hover->to(0);
        QAbstractButton::leaveEvent(e);
    }

private:
    Tween* m_hover;
};

namespace {

// Library · empty: three cards, the middle one dashed with a plus.
class EmptyArt : public QWidget {
public:
    EmptyArt()
    {
        setFixedSize(240, 180);
        connect(&Theme::instance(), &Theme::changed, this, qOverload<>(&QWidget::update));
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        const QRectF card(-48, -72, 96, 144);
        auto side = [&](qreal dx, qreal angle) {
            p.save();
            p.translate(width() / 2.0 + dx, 92);
            p.rotate(angle);
            p.setPen(Qt::NoPen);
            p.setBrush(QColor(0, 0, 0, Theme::instance().isDark() ? 60 : 14));
            p.drawRoundedRect(card.translated(0, 4), 8, 8);
            p.setBrush(c.surface);
            p.setPen(QPen(c.border, 1));
            p.drawRoundedRect(card, 8, 8);
            p.restore();
        };
        side(-52, -8);
        side(52, 8);
        p.save();
        p.translate(width() / 2.0, 90);
        p.setBrush(c.surface);
        p.setPen(Qt::NoPen);
        p.drawRoundedRect(card, 8, 8);
        QPen dash(c.borderStrong, 1, Qt::DashLine);
        dash.setDashPattern({3, 3});
        p.setPen(dash);
        p.setBrush(c.bg);
        p.drawRoundedRect(card.adjusted(0.5, 0.5, -0.5, -0.5), 8, 8);
        Icon::paint(p, QRectF(-12, -12, 24, 24), QStringLiteral("plus"), c.text3, 20);
        p.restore();
    }
};

// While a folder is dragged over the page.
class DropOverlay : public QWidget {
public:
    explicit DropOverlay(QWidget* parent)
        : QWidget(parent)
    {
        setAttribute(Qt::WA_TransparentForMouseEvents);
        hide();
    }

protected:
    void paintEvent(QPaintEvent*) override
    {
        const Palette& c = Theme::instance().palette();
        QPainter p(this);
        p.setRenderHint(QPainter::Antialiasing);
        const QRectF r = QRectF(rect()).adjusted(12, 12, -12, -12);
        p.setBrush(Theme::withAlpha(c.accentSoft, 0.85));
        QPen pen(c.accent, 1.5, Qt::DashLine);
        pen.setDashPattern({4, 3});
        p.setPen(pen);
        p.drawRoundedRect(r, 14, 14);
        Icon::paint(p, QRectF(r.center().x() - 12, r.center().y() - 36, 24, 24), QStringLiteral("folder"), c.accentText, 22);
        p.setFont(Theme::font(14, 600));
        p.setPen(c.accentText);
        p.drawText(QRectF(r.left(), r.center().y() - 4, r.width(), 20), Qt::AlignCenter, QStringLiteral("Drop to add this folder to the library"));
    }
};

}

LibraryPage::LibraryPage(Services& services, QWidget* parent)
    : QWidget(parent)
    , m_s(services)
    , m_search(new SearchBox)
    , m_addGames(new Button(QStringLiteral("Add games"), Button::Variant::Secondary, Button::Size::Small, QStringLiteral("plus")))
    , m_hero(new JumpBackHero)
    , m_banner(new Shell(QStringLiteral("Now playing"), QStringLiteral("gamepad")))
    , m_bannerHero(new GameHero(QSize(56, 70)))
    , m_bannerState(new Badge({}, Theme::Tone::Success, Badge::Kind::Chip))
    , m_bannerHeld(new Badge({}, Theme::Tone::Warning, Badge::Kind::Chip))
    , m_resume(new Button(QStringLiteral("Resume"), Button::Variant::Secondary, Button::Size::Small, QStringLiteral("play")))
    , m_stop(new Button(QStringLiteral("Stop game"), Button::Variant::DangerSecondary, Button::Size::Small, QStringLiteral("stop")))
    , m_games(new Shell(QStringLiteral("All games"), QStringLiteral("library")))
    , m_sectionHint(new Label(QStringLiteral("Title, publisher and folder name"), Label::Style::Caption, Theme::Role::Text3))
    , m_sort(new SortButton)
    , m_gridHost(new QWidget)
    , m_grid(new QGridLayout(m_gridHost))
    , m_addTile(new CoverTile(CoverTile::Kind::AddGames))
    , m_empty(new QWidget)
    , m_noResults(new QWidget)
    , m_noResultsTitle(new Label({}, Label::Style::SectionTitle))
{
    setAcceptDrops(true);
    const PageScaffold page = makePageScaffold(this, QStringLiteral("Library"), Metrics::PageColumnWide);
    m_header = page.header;
    m_header->addAction(m_search);
    m_header->addAction(m_addGames);

    // the paused / running banner
    m_banner->setObjectName(QStringLiteral("nowPlaying"));
    m_banner->addHeaderWidget(m_bannerHeld);
    m_banner->addHeaderWidget(m_bannerState);
    m_banner->body()->addWidget(m_bannerHero);
    m_bannerHero->addAction(m_stop);
    m_bannerHero->addAction(m_resume);
    m_resume->setVariant(Button::Variant::Primary);
    m_stop->setButtonSize(Button::Size::Small);

    page.content->addWidget(m_hero);
    page.content->addWidget(m_banner);

    // All games / Results for "...": the grid in a shell, the sort menu in its strip
    m_games->addHeaderWidget(m_sectionHint);
    m_games->addHeaderWidget(m_sort);
    m_grid->setContentsMargins(0, 0, 0, 0);
    m_grid->setHorizontalSpacing(kTileGap);
    m_grid->setVerticalSpacing(28 - 2 * CoverTile::Ring);
    m_grid->setAlignment(Qt::AlignLeft | Qt::AlignTop);
    auto* gridPad = new QWidget;
    auto* gp = new QVBoxLayout(gridPad);
    gp->setContentsMargins(20 - kInset, 20 - kInset, 20 - kInset, 20 - kInset);
    // the host's width follows the page, never the tiles laid out at the last width, so a narrower
    // window takes columns away
    m_gridHost->setSizePolicy(QSizePolicy::Ignored, QSizePolicy::Preferred);
    gp->addWidget(m_gridHost);
    m_gridHost->installEventFilter(this);
    m_games->body()->addWidget(gridPad);
    page.content->addWidget(m_games);

    // Library · empty
    auto* ev = new QVBoxLayout(m_empty);
    ev->setContentsMargins(0, 56, 0, 0);
    ev->setSpacing(0);
    ev->addWidget(new EmptyArt, 0, Qt::AlignHCenter);
    ev->addSpacing(28);
    ev->addWidget(new Label(QStringLiteral("Add your first game"), Label::Style::Display), 0, Qt::AlignHCenter);
    ev->addSpacing(12);
    auto* emptyText = new Label(QStringLiteral("Pick a folder that holds extracted Xbox Series titles. XSEmu Launcher checks each subfolder for a MicrosoftGame.config and adds what it finds."),
                                Label::Style::Body, Theme::Role::Text2);
    emptyText->setAlignment(Qt::AlignHCenter);
    emptyText->setWordWrap(true);
    emptyText->setFixedWidth(440);
    ev->addLayout(centred(emptyText));
    ev->addSpacing(24);
    auto* emptyAdd = new Button(QStringLiteral("Add games folder"), Button::Variant::Primary, Button::Size::Large, QStringLiteral("folder"));
    ev->addWidget(emptyAdd, 0, Qt::AlignHCenter);
    ev->addSpacing(14);
    ev->addWidget(new Label(QStringLiteral("You can also drop a folder anywhere on this window"), Label::Style::Caption, Theme::Role::Text3), 0, Qt::AlignHCenter);
    page.content->addWidget(m_empty);

    // Library · search, no results
    auto* nv = new QVBoxLayout(m_noResults);
    nv->setContentsMargins(0, 96, 0, 0);
    nv->setSpacing(0);
    auto* searchTile = new Card(Card::Kind::Sunken, 12);
    searchTile->setFixedSize(48, 48);
    auto* st = new QVBoxLayout(searchTile);
    st->setContentsMargins(0, 0, 0, 0);
    st->addWidget(new IconView(QStringLiteral("search"), Theme::Role::Text2, 18), 0, Qt::AlignCenter);
    nv->addWidget(searchTile, 0, Qt::AlignHCenter);
    nv->addSpacing(20);
    nv->addWidget(m_noResultsTitle, 0, Qt::AlignHCenter);
    nv->addSpacing(10);
    auto* noText = new Label(QStringLiteral("Search looks at titles, publishers and folder names in your library. The game may be in a folder XSEmu Launcher doesn't scan yet."),
                             Label::Style::Body, Theme::Role::Text2);
    noText->setAlignment(Qt::AlignHCenter);
    noText->setWordWrap(true);
    noText->setFixedWidth(390);
    nv->addLayout(centred(noText));
    nv->addSpacing(20);
    auto* noRow = new QHBoxLayout;
    noRow->setSpacing(6);
    noRow->addStretch(1);
    auto* clear = new Button(QStringLiteral("Clear search"), Button::Variant::Secondary, Button::Size::Small);
    auto* noAdd = new Button(QStringLiteral("Add games folder"), Button::Variant::Secondary, Button::Size::Small, QStringLiteral("folder"));
    noRow->addWidget(clear);
    noRow->addWidget(noAdd);
    noRow->addStretch(1);
    nv->addLayout(noRow);
    page.content->addWidget(m_noResults);
    page.content->addStretch(1);

    m_dropOverlay = new DropOverlay(this);

    connect(m_search, &SearchBox::textChanged, this, &LibraryPage::rebuild);
    connect(m_addGames, &Button::clicked, this, &LibraryPage::addGamesRequested);
    connect(m_addTile, &CoverTile::clicked, this, &LibraryPage::addGamesRequested);
    connect(emptyAdd, &Button::clicked, this, &LibraryPage::addGamesRequested);
    connect(noAdd, &Button::clicked, this, &LibraryPage::addGamesRequested);
    connect(clear, &Button::clicked, this, [this] { m_search->setText({}); });
    connect(m_hero->play(), &Button::clicked, this, [this] { requestPlay(m_heroGame); });
    connect(m_hero->details(), &Button::clicked, this, [this] { emit detailsRequested(m_heroGame); });
    connect(m_resume, &Button::clicked, this, [this] {
        if (m_s.emulator.state() == EmulatorController::State::Paused)
            m_s.emulator.resume();
        emit nowPlayingRequested();
    });
    connect(m_stop, &Button::clicked, &m_s.gate, &ProcessGate::stopOwner);
    connect(m_sort, &QAbstractButton::clicked, this, [this] {
        QMenu menu(this);
        const QList<QPair<QString, QString>> options = {
            {QStringLiteral("recent"), QStringLiteral("Recently played")},
            {QStringLiteral("name"), QStringLiteral("Name")},
            {QStringLiteral("size"), QStringLiteral("Install size")},
        };
        for (const auto& o : options) {
            QAction* a = menu.addAction(o.second);
            a->setCheckable(true);
            a->setChecked(m_s.settings.librarySort() == o.first);
            a->setData(o.first);
        }
        if (QAction* chosen = menu.exec(m_sort->mapToGlobal(QPoint(0, m_sort->height() + 4))))
            m_s.settings.setLibrarySort(chosen->data().toString());
    });
    connect(&m_s.library, &Library::gamesChanged, this, &LibraryPage::rebuild);
    connect(&m_s.covers, &CoverArtService::artChanged, this, &LibraryPage::rebuild);
    connect(&m_s.gate, &ProcessGate::changed, this, &LibraryPage::refreshState);
    connect(&m_s.shaderCache, &ShaderCacheMonitor::changed, this, &LibraryPage::refreshState);
    connect(&m_s.emulator, &EmulatorController::stateChanged, this, &LibraryPage::refreshState);
    connect(&m_s.emulator, &EmulatorController::statsChanged, this, &LibraryPage::refreshState);
    connect(&m_s.settings, &AppSettings::changed, this, [this](const QString& key) {
        if (key == QLatin1String(AppSettings::Key::LibrarySort) || key == QLatin1String(AppSettings::Key::PlayStats))
            rebuild();
        else if (key == QLatin1String(AppSettings::Key::RecentWarmups) || key == QLatin1String(AppSettings::Key::RunProfile)
                 || key == QLatin1String(AppSettings::Key::GameOverrides))
            refreshState();
    });
    rebuild();
}

void LibraryPage::requestPlay(const Game& game)
{
    if (!game.isValid())
        return;
    LaunchErrors::confirmPlay(window(), m_s, game, [this, game] { emit playRequested(game); }, [this, game] { emit warmupRequested(game); });
}

GameList LibraryPage::sorted(const GameList& games) const
{
    GameList out = games;
    const QString sort = m_s.settings.librarySort();
    auto byTitle = [](const Game& a, const Game& b) { return QString::localeAwareCompare(a.title(), b.title()) < 0; };
    if (sort == QLatin1String("name")) {
        std::stable_sort(out.begin(), out.end(), byTitle);
    } else if (sort == QLatin1String("size")) {
        std::stable_sort(out.begin(), out.end(), [](const Game& a, const Game& b) { return a.sizeBytes > b.sizeBytes; });
    } else {
        QHash<QString, QDateTime> last;
        for (const Game& g : games)
            last.insert(g.titleId(), m_s.settings.lastPlayed(g.titleId()));
        std::stable_sort(out.begin(), out.end(), [&](const Game& a, const Game& b) {
            const QDateTime la = last.value(a.titleId());
            const QDateTime lb = last.value(b.titleId());
            if (la.isValid() != lb.isValid())
                return la.isValid();
            if (la.isValid() && la != lb)
                return la > lb;
            return QString::localeAwareCompare(a.title(), b.title()) < 0;
        });
    }
    return out;
}

void LibraryPage::rebuild()
{
    const GameList all = sorted(m_s.library.games());
    const QString needle = m_search->text().trimmed();
    m_shown.clear();
    for (const Game& g : all) {
        if (needle.isEmpty() || g.title().contains(needle, Qt::CaseInsensitive) || g.publisher.contains(needle, Qt::CaseInsensitive)
            || QFileInfo(g.folder).fileName().contains(needle, Qt::CaseInsensitive))
            m_shown << g;
    }
    qDeleteAll(m_tiles);
    m_tiles.clear();
    for (const Game& g : std::as_const(m_shown)) {
        auto* tile = new CoverTile(CoverTile::Kind::NoArt, m_gridHost);
        tile->setTitle(g.title());
        if (const QPixmap art = m_s.art(g.titleId(), CoverCache::Kind::Grid); !art.isNull())
            tile->setArt(art);
        connect(tile, &CoverTile::clicked, this, [this, g] { emit detailsRequested(g); });
        connect(tile, &CoverTile::playClicked, this, [this, g] { requestPlay(g); });
        connect(tile, &CoverTile::doubleClicked, this, [this, g] { requestPlay(g); });
        m_tiles << tile;
        m_s.covers.request(g);
    }

    const bool noGames = all.isEmpty();
    const bool searching = !needle.isEmpty();
    const bool noMatches = !noGames && m_shown.isEmpty();
    if (noGames)
        m_header->setSubtitle(QStringLiteral("No games yet"));
    else if (searching)
        m_header->setSubtitle(QStringLiteral("%1 of %2 games").arg(m_shown.size()).arg(all.size()));
    else
        m_header->setSubtitle(all.size() == 1 ? QStringLiteral("1 game") : QStringLiteral("%1 games").arg(all.size()));
    m_search->setVisible(!noGames);
    m_empty->setVisible(noGames);
    m_noResults->setVisible(noMatches);
    m_noResultsTitle->setText(QStringLiteral("No games match \u201C%1\u201D").arg(needle));
    m_games->setVisible(!noGames && !noMatches);
    m_games->setTitle(searching ? QStringLiteral("Results for \u201C%1\u201D").arg(needle) : QStringLiteral("All games"));
    m_sectionHint->setVisible(searching);
    m_sort->setVisible(!searching);
    const QString sort = m_s.settings.librarySort();
    m_sort->setText(sort == QLatin1String("name") ? QStringLiteral("Name") : sort == QLatin1String("size") ? QStringLiteral("Install size") : QStringLiteral("Recently played"));
    m_sort->updateGeometry();
    m_addTile->setVisible(!searching);

    // the game played last
    m_heroGame = {};
    QDateTime newest;
    for (const Game& g : all) {
        const QDateTime last = m_s.settings.lastPlayed(g.titleId());
        if (last.isValid() && (!newest.isValid() || last > newest)) {
            newest = last;
            m_heroGame = g;
        }
    }
    m_columns = 0;
    layoutGrid();
    refreshState();
}

void LibraryPage::refreshState()
{
    const ShaderCacheInfo& cache = m_s.shaderCache.snapshot();
    const QList<WarmupRun> recent = m_s.settings.recentWarmups();
    const EmulatorController::State st = m_s.emulator.state();
    const QString playingId = st == EmulatorController::State::Idle ? QString() : m_s.emulator.game().titleId();
    const QString blockedBy = m_s.gate.isFree() ? QString() : m_s.gate.ownerTitle();
    for (int i = 0; i < m_tiles.size(); ++i) {
        const Game& g = m_shown[i];
        CoverTile* tile = m_tiles[i];
        const bool isPlaying = !playingId.isEmpty() && g.titleId() == playingId;
        TileStatus status = shaderStatus(shownShaderState(m_s.settings, g.titleId(), recent, cache));
        if (!g.exeExists)
            status = {QStringLiteral("Game files missing"), Theme::Tone::Danger};
        if (isPlaying) {
            switch (st) {
            case EmulatorController::State::Booting: status = {QStringLiteral("Starting"), Theme::Tone::Accent}; break;
            case EmulatorController::State::Running:
                status = m_s.emulator.runner().speaksCoreProtocol() ? TileStatus{QStringLiteral("Playing · in Now playing"), Theme::Tone::Success}
                                                           : TileStatus{QStringLiteral("Running · own window"), Theme::Tone::Accent};
                break;
            case EmulatorController::State::Paused: status = {QStringLiteral("Paused · in Now playing"), Theme::Tone::Warning}; break;
            case EmulatorController::State::Stopping: status = {QStringLiteral("Stopping"), Theme::Tone::Neutral}; break;
            case EmulatorController::State::Idle: break;
            }
        }
        tile->setStatus(status.text, status.tone);
        tile->setSelected(isPlaying);
        const bool locked = !blockedBy.isEmpty() && !isPlaying;
        const QString reason = m_s.gate.owner() == ProcessGate::Owner::Warmup ? QStringLiteral("Wait for the warm-up")
                                                                                : QStringLiteral("Stop %1 to play").arg(blockedBy);
        tile->setLocked(locked, locked ? reason : QString());
    }

    const bool active = st != EmulatorController::State::Idle;
    const bool searching = !m_search->text().trimmed().isEmpty();
    Motion::reveal(m_banner, active && !searching);
    Motion::reveal(m_hero, !active && !searching && m_heroGame.isValid());
    if (m_heroGame.isValid()) {
        QStringList meta;
        if (!m_heroGame.publisher.isEmpty())
            meta << m_heroGame.publisher;
        const qint64 played = m_s.settings.playSeconds(m_heroGame.titleId());
        if (played > 0)
            meta << QStringLiteral("%1 played").arg(Format::playTime(played));
        meta << QStringLiteral("last played %1").arg(sentenceCase(Format::ago(m_s.settings.lastPlayed(m_heroGame.titleId()))));
        const TileStatus shaders = shaderStatus(shownShaderState(m_s.settings, m_heroGame.titleId(), recent, cache));
        m_hero->set(m_heroGame.title(), meta.join(QStringLiteral(" \u00B7 ")), m_s.art(m_heroGame.titleId(), CoverCache::Kind::Grid),
                    m_s.art(m_heroGame.titleId(), CoverCache::Kind::Hero), shaders.text, shaders.tone);
    }
    if (active) {
        const Game g = m_s.emulator.game();
        const bool paused = st == EmulatorController::State::Paused;
        m_bannerHero->setGame(g.title(), m_s.art(g.titleId(), CoverCache::Kind::Grid), m_s.art(g.titleId(), CoverCache::Kind::Hero));
        const QString word = paused ? QStringLiteral("Paused")
                           : st == EmulatorController::State::Booting  ? QStringLiteral("Starting")
                           : st == EmulatorController::State::Stopping ? QStringLiteral("Stopping")
                                                                       : QStringLiteral("Running");
        m_bannerState->setText(word);
        m_bannerState->setTone(paused ? Theme::Tone::Warning : st == EmulatorController::State::Stopping ? Theme::Tone::Neutral : Theme::Tone::Success);
        m_bannerState->setPulse(st == EmulatorController::State::Running || st == EmulatorController::State::Booting);
        const qint64 held = m_s.emulator.stats().heldBytes;
        m_bannerHeld->setVisible(held > 0);
        m_bannerHeld->setText(QStringLiteral("%1 held").arg(Format::gigabytes(held)));
        m_bannerHeld->setTone(Theme::Tone::Warning);
        m_bannerHero->setLine(paused ? QStringLiteral("A paused game keeps its memory. Warm-ups and other games wait until you stop it, because only one emulator runs at a time.")
                                     : QStringLiteral("Warm-ups and other games wait until you stop it, because only one emulator runs at a time."));
        m_resume->setText(paused ? QStringLiteral("Resume") : QStringLiteral("Back to game"));
        m_resume->setIconName(paused ? QStringLiteral("play-bold") : QString());
        m_resume->setVisible(st != EmulatorController::State::Stopping);
        m_stop->setEnabled(st != EmulatorController::State::Stopping);
        const RunnerSpec& runner = m_s.emulator.runner();
        if (!runner.speaksCoreProtocol()) {
            if (st == EmulatorController::State::Running)
                m_bannerState->setText(QStringLiteral("Own window"));
            m_bannerHeld->setTone(Theme::Tone::Accent);
            m_bannerHeld->setText(runner.name);
            m_bannerHeld->setVisible(true);
            m_bannerHero->setLine(QStringLiteral("%1 can't embed in the launcher, so the game has a separate window. Pause and the overlay aren't available here; "
                                                 "Stop game ends it. Other games and warm-ups wait until it stops.").arg(runner.name));
            m_resume->setText(QStringLiteral("Show window"));
            m_resume->setIconName(QStringLiteral("play-bold"));
            m_resume->setVisible(st == EmulatorController::State::Running);
        }
    }
}

void LibraryPage::resizeEvent(QResizeEvent* e)
{
    QWidget::resizeEvent(e);
    m_dropOverlay->setGeometry(rect());
    layoutGrid();
}

bool LibraryPage::eventFilter(QObject* o, QEvent* e)
{
    if (o == m_gridHost && e->type() == QEvent::Resize)
        layoutGrid();
    return QWidget::eventFilter(o, e);
}

void LibraryPage::layoutGrid()
{
    const int tileW = CoverTile::ArtWidth + 2 * CoverTile::Ring;
    const int avail = m_gridHost->width() > 0 ? m_gridHost->width() : width() - 2 * Metrics::PagePadding - 40;
    const int columns = qMax(1, (avail + kTileGap) / (tileW + kTileGap));
    if (columns == m_columns)
        return;
    m_columns = columns;
    while (m_grid->count())
        delete m_grid->takeAt(0);
    QList<CoverTile*> all = m_tiles;
    if (m_search->text().trimmed().isEmpty())
        all << m_addTile;
    for (int i = 0; i < all.size(); ++i)
        m_grid->addWidget(all[i], i / columns, i % columns, Qt::AlignTop | Qt::AlignLeft);
}

void LibraryPage::dragEnterEvent(QDragEnterEvent* e)
{
    if (droppedFolders(e->mimeData()).isEmpty())
        return;
    e->acceptProposedAction();
    m_dropOverlay->raise();
    m_dropOverlay->show();
}

void LibraryPage::dragLeaveEvent(QDragLeaveEvent*)
{
    m_dropOverlay->hide();
}

void LibraryPage::dropEvent(QDropEvent* e)
{
    m_dropOverlay->hide();
    const QStringList dropped = droppedFolders(e->mimeData());
    if (dropped.isEmpty())
        return;
    QStringList folders = m_s.settings.gameFolders();
    for (const QString& f : dropped) {
        if (!folders.contains(f))
            folders << f;
    }
    m_s.settings.setGameFolders(folders);
    e->acceptProposedAction();
}
