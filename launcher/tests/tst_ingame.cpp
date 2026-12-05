// The in-game view end to end: MainWindow launches fake-xsemu through EmulatorController with
// --host-hwnd and --control-pipe, and the test drives it with real clicks on the game bar and the
// exit screens, plus the launcher's own F1/F3/F11/Esc keys. A third-party runner (fake-xsemu playing
// Kelvaroq) is never embedded: it keeps its own window and the floating bar follows it.
#include "DevFixtures.h"
#include "EmulatorController.h"
#include "LaunchConfig.h"
#include "GameOverrides.h"
#include "Library.h"
#include "Paths.h"
#include "Runner.h"
#include "RunnerManager.h"
#include "app/Services.h"
#include "shell/FloatingBar.h"
#include "shell/InGameView.h"
#include "pages/FirstLaunchPage.h"
#include "pages/GameDetailsPage.h"
#include "pages/RunsWithPicker.h"
#include "shell/LaunchErrors.h"
#include "shell/MainWindow.h"
#include "theme/Theme.h"
#include "TitleConfig.h"
#include "widgets/Badge.h"
#include "widgets/GameHero.h"
#include "widgets/Button.h"
#include "widgets/SegmentedControl.h"
#include "widgets/Text.h"

#include <QAbstractButton>
#include <QApplication>
#include <QComboBox>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QGridLayout>
#include <QJsonArray>
#include <QLineEdit>
#include <QMap>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPixmap>
#include <QVBoxLayout>
#include <QLabel>
#include <QStandardPaths>
#include <QTemporaryDir>
#include <QTest>

using State = EmulatorController::State;

class TestInGame : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void init();
    void cleanup();
    void playPauseOverlayFullscreenBack();
    void stopReturnsToLibrary();
    void runnerKeepsItsOwnWindow();
    void crashScreen_data();
    void crashScreen();
    void xsemuWarmupIsOff();
    void warmupFailureOffersContinueAndPlay();
    void consolePresetPinnedForDexNom();
    void actionBarFitsTheSmallestWindow();
    void aCompactButtonKeepsItsLabelInTheTooltip();
    void qualityPresetsShowAndApply();
    void shippedDesignSurfaces();
    void longHeroNameKeepsItsActionsInside();
    void qualityPresetsOffWithoutCore();
    void runnerChoicesArePerGame();
    void overrideRowsFollowTheRunner();
    void runnerSwitchesArePerGame();
    void coreSettingsArePerGame();

private:
    QAbstractButton* button(const char* name) const;
    void click(const char* name);
    Game fixtureGame(const QString& title) const;
    QStringList overrideCaptions() const;

    QTemporaryDir m_fixtures;
    std::unique_ptr<QTemporaryDir> m_dir;
    std::unique_ptr<Services> m_s;
    std::unique_ptr<MainWindow> m_w;
    GameList m_games;
};

void TestInGame::initTestCase()
{
    QStandardPaths::setTestModeEnabled(true);
    qputenv("XSEMU_EMULATOR", XSEMU_FAKE_EMULATOR_PATH);
    qputenv("FAKE_XSEMU_TICK_MS", "5");
    qputenv("XSEMU_RUNNERS_DIR", m_fixtures.filePath(QStringLiteral("runners")).toUtf8());
    QFile feed(m_fixtures.filePath(QStringLiteral("feed.json")));
    QVERIFY(feed.open(QIODevice::WriteOnly));
    feed.write(R"({"kelvaroq": {"keep": true}})");
    feed.close();
    qputenv("XSEMU_RUNNER_FEED", feed.fileName().toUtf8());
    QVERIFY(DevFixtures::materialize(QStringLiteral(XSEMU_FIXTURES_DIR "/games"), m_fixtures.filePath(QStringLiteral("games"))));
    m_games = Library::scan({m_fixtures.filePath(QStringLiteral("games"))}, 3, false);
    QCOMPARE(m_games.size(), 4);
    Theme::instance().install(*qApp);
}

void TestInGame::init()
{
    m_dir = std::make_unique<QTemporaryDir>();
    qputenv("XCL_DATA_ROOT", m_dir->filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("XSEMU_LAUNCHER_DATA", m_dir->filePath(QStringLiteral("launcher")).toUtf8()); // settings start fresh for each test
    qputenv("FAKE_XSEMU_SCENARIO", "ok");
    m_s = std::make_unique<Services>();
    m_s->settings.setLaunchNeedMb(0);
    m_s->settings.setFirstLaunchDone(true);
    m_s->settings.setGameFolders({m_fixtures.filePath(QStringLiteral("games"))});
    m_w = std::make_unique<MainWindow>(*m_s);
    m_w->resize(1280, 800);
    m_w->show();
    QVERIFY(QTest::qWaitForWindowExposed(m_w.get()));
}

void TestInGame::cleanup()
{
    if (m_s->emulator.isActive()) {
        m_s->emulator.stop();
        QTRY_COMPARE_WITH_TIMEOUT(m_s->emulator.state(), State::Idle, 10000);
    }
    m_w.reset();
    m_s.reset();
    m_dir.reset();
}

QAbstractButton* TestInGame::button(const char* name) const
{
    return m_w->inGameView()->findChild<QAbstractButton*>(QLatin1String(name));
}

void TestInGame::click(const char* name)
{
    QAbstractButton* b = button(name);
    QVERIFY2(b, name);
    QTRY_VERIFY2_WITH_TIMEOUT(b->isVisible() && b->isEnabled(), qPrintable(QStringLiteral("%1 ingame=%2 view=%3 win=%4 visibleToView=%5 st=%6").arg(QLatin1String(name)).arg(m_w->isInGame()).arg(m_w->inGameView()->isVisible()).arg(m_w->isVisible()).arg(b->isVisibleTo(m_w->inGameView())).arg(int(m_s->emulator.state()))), 5000);
    QTest::mouseClick(b, Qt::LeftButton);
}

Game TestInGame::fixtureGame(const QString& title) const
{
    for (const Game& g : m_games) {
        if (g.title() == title)
            return g;
    }
    return {};
}

void TestInGame::playPauseOverlayFullscreenBack()
{
    EmulatorController& emu = m_s->emulator;
    m_w->play(fixtureGame(QStringLiteral("Signal Garden")));
    QVERIFY(m_w->isInGame());
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Running, 10000);
    QTRY_VERIFY_WITH_TIMEOUT(emu.stats().fps.has_value(), 5000);

    click("barPause");
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Paused, 5000);
    click("pausedResume");
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Running, 5000);

    QVERIFY(!emu.overlayOn());
    click("barOverlay");
    QTRY_VERIFY_WITH_TIMEOUT(emu.overlayOn(), 5000);
    QVERIFY(button("barOverlay")->isChecked());
    m_w->inGameView()->handleKey(QStringLiteral("F3"));
    QTRY_VERIFY_WITH_TIMEOUT(!emu.overlayOn(), 5000);

    m_w->inGameView()->handleKey(QStringLiteral("F1"));
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Paused, 5000);
    m_w->inGameView()->handleKey(QStringLiteral("F1"));
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Running, 5000);

    click("barFullscreen");
    QTRY_VERIFY_WITH_TIMEOUT(m_w->inGameView()->isFullScreen(), 5000);
    QTRY_VERIFY_WITH_TIMEOUT(m_w->inGameView()->findChild<QWidget*>(QStringLiteral("keyHint"))->isVisible(), 5000);
    m_w->inGameView()->handleKey(QStringLiteral("Escape"));
    QTRY_VERIFY_WITH_TIMEOUT(!m_w->inGameView()->isFullScreen(), 5000);

    // Back to Library keeps the game, paused, under Now playing.
    click("barBack");
    QVERIFY(!m_w->isInGame());
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Paused, 5000);
    QVERIFY(emu.isActive());
}

void TestInGame::runnerKeepsItsOwnWindow()
{
    const RunnerSpec* spec = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(spec);
    const QString exe = QDir(spec->installDir()).filePath(spec->executable);
    QDir().mkpath(QFileInfo(exe).absolutePath());
    QFile::remove(exe);
    QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH), exe));
    QFile rec(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(rec.open(QIODevice::WriteOnly | QIODevice::Truncate));
    rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id}, {QStringLiteral("version"), spec->pinnedVersion()}, {QStringLiteral("executable"), spec->executable}}).toJson());
    rec.close();

    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_s->settings.setGameOverride(game.titleId(), QStringLiteral("runner"), QStringLiteral("kelvaroq"));
    EmulatorController& emu = m_s->emulator;
    m_w->play(game);
    QVERIFY(emu.isActive());
    QCOMPARE(emu.runner().id, QStringLiteral("kelvaroq"));
    QVERIFY(!m_w->isInGame()); // never embedded: the library stays, the game gets its own window
    QVERIFY(!emu.canPause() && !emu.canOverlay());
    if (QGuiApplication::platformName() != QLatin1String("xcb") && QGuiApplication::platformName() != QLatin1String("windows")) {
        emu.stop();
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Idle, 15000);
        QSKIP("finding the runner's own window needs X11 or Windows");
    }
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Running, 10000);
    QVERIFY(emu.gameWindow() != 0);
    FloatingBar* bar = m_w->floatingBar();
    QTRY_VERIFY_WITH_TIMEOUT(bar->isVisible(), 5000);
    auto* stop = bar->findChild<QAbstractButton*>(QStringLiteral("floatingStop"));
    QVERIFY(stop);
    QTest::mouseClick(stop, Qt::LeftButton);
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), State::Idle, 15000);
    QTRY_VERIFY_WITH_TIMEOUT(!bar->isVisible(), 5000);
}

void TestInGame::stopReturnsToLibrary()
{
    qputenv("FAKE_XSEMU_SCENARIO", "slow_boot");
    m_w->play(fixtureGame(QStringLiteral("Signal Garden")));
    QCOMPARE(m_s->emulator.state(), State::Booting);
    QTRY_VERIFY_WITH_TIMEOUT(m_s->emulator.hello().has_value(), 10000);
    QCOMPARE(m_s->emulator.state(), State::Booting);
    click("barStop");
    QTRY_COMPARE_WITH_TIMEOUT(m_s->emulator.state(), State::Idle, 10000);
    QTRY_VERIFY_WITH_TIMEOUT(!m_w->isInGame(), 5000);
    QVERIFY(!m_w->inGameView()->showingExit());
}

void TestInGame::crashScreen_data()
{
    QTest::addColumn<QByteArray>("scenario");
    QTest::addColumn<QString>("relaunchText");
    QTest::newRow("crash") << QByteArray("crash") << QStringLiteral("Relaunch");
    QTest::newRow("device_removed") << QByteArray("device_removed") << QStringLiteral("Relaunch");
    QTest::newRow("files_missing") << QByteArray("files_missing") << QStringLiteral("Try again");
}

void TestInGame::crashScreen()
{
    QFETCH(QByteArray, scenario);
    QFETCH(QString, relaunchText);
    qputenv("FAKE_XSEMU_SCENARIO", scenario);
    const Game game = fixtureGame(QStringLiteral("Coastline Drive"));
    m_w->play(game);
    QTRY_COMPARE_WITH_TIMEOUT(m_s->emulator.state(), State::Idle, 15000);
    QVERIFY(m_w->isInGame());
    QTRY_VERIFY_WITH_TIMEOUT(m_w->inGameView()->showingExit(), 5000);
    QCOMPARE(button("exitRelaunch")->text(), relaunchText);

    // Restart from the exit screen launches the same game again.
    qputenv("FAKE_XSEMU_SCENARIO", "ok");
    click("exitRelaunch");
    QTRY_COMPARE_WITH_TIMEOUT(m_s->emulator.state(), State::Running, 10000);
    QCOMPARE(m_s->emulator.game().titleId(), game.titleId());
    QVERIFY(!m_w->inGameView()->showingExit());
    m_s->emulator.stop();
    QTRY_VERIFY_WITH_TIMEOUT(!m_w->isInGame(), 10000);
}

// The XSEmu warm-up ships turned off: it can't start, Play never asks for it, and the Warm-up page and
// Game details offer none, even for a game whose last warm-up failed (which asks once it is on).
void TestInGame::xsemuWarmupIsOff()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    QVERIFY(!m_s->settings.xsemuWarmup());
    WarmupRun failed;
    failed.titleId = garden.titleId();
    failed.titleName = garden.title();
    failed.result = WarmupRun::Result::Failed;
    failed.finishedAt = QDateTime::currentDateTime();
    m_s->settings.addRecentWarmup(failed);

    QString error;
    QVERIFY(!m_s->warmup.start(false, garden, &error));
    QCOMPARE(error, QStringLiteral("The XSEmu Core warm-up is turned off in this build."));
    QVERIFY(m_s->gate.isFree());
    QCOMPARE(m_s->warmup.state(), WarmupController::State::Idle);

    QVERIFY(!LaunchErrors::shadersCold(*m_s, garden));
    bool played = false;
    bool warmedUp = false;
    LaunchErrors::confirmPlay(m_w.get(), *m_s, garden, [&] { played = true; }, [&] { warmedUp = true; });
    QVERIFY(played);
    QVERIFY(!warmedUp);

    const auto visibleText = [](const QWidget* root) {
        QStringList out;
        for (const QAbstractButton* b : root->findChildren<QAbstractButton*>()) {
            if (b->isVisibleTo(root))
                out << b->text();
        }
        for (const QLabel* l : root->findChildren<QLabel*>()) {
            if (l->isVisibleTo(root))
                out << l->text();
        }
        return out.join(QLatin1Char('\n'));
    };
    m_w->showGameDetails(garden);
    QApplication::processEvents();
    const QString details = visibleText(m_w->gameDetailsPage());
    QVERIFY2(!details.contains(QLatin1String("Warm up")) && !details.contains(QLatin1String("Warm-up failed")), qPrintable(details));
    m_w->showPage(Page::Warmup);
    QApplication::processEvents();
    QWidget* warmupPage = nullptr;
    for (QWidget* child : m_w->gameDetailsPage()->parentWidget()->findChildren<QWidget*>(Qt::FindDirectChildrenOnly)) {
        if (QByteArray(child->metaObject()->className()) == "WarmupPage")
            warmupPage = child;
    }
    QVERIFY(warmupPage);
    const QString page = visibleText(warmupPage);
    QVERIFY2(page.contains(QLatin1String("The XSEmu Core warm-up is turned off in this build.")), qPrintable(page));
    QVERIFY2(!page.contains(QLatin1String("Start warm-up")) && !page.contains(QLatin1String("Warm up ")) && !page.contains(QLatin1String("Retry")), qPrintable(page));

    m_s->settings.setXsemuWarmup(true);
    QVERIFY(LaunchErrors::shadersCold(*m_s, garden));
}

// A warm-up that failed leaves the page usable: what is left is named, Continue continues that pass,
// a full pass is one click away, and Play stays available (the gate is free once the pass ended).
void TestInGame::warmupFailureOffersContinueAndPlay()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_s->settings.setXsemuWarmup(true);

    WarmupRun run;
    run.titleId = garden.titleId();
    run.titleName = garden.title();
    run.done = 2180;
    run.total = 3120;
    run.tookS = 96;
    run.exitCode = 3;
    run.result = WarmupRun::Result::Failed;
    run.finishedAt = QDateTime::currentDateTime();
    WarmupController::Progress progress;
    progress.targets = 3120;
    progress.done = 2180;
    progress.total = 3120;
    progress.phase = QStringLiteral("bound");
    progress.passDone = 2180;
    m_s->settings.clearRecentWarmups();
    m_s->settings.addRecentWarmup(run);
    m_s->warmup.simulateForScreenshot(WarmupController::State::Failed, garden, progress,
                                      QStringLiteral("the driver compile crashed (0xC0000005)"), run);
    m_w->showPage(Page::Warmup);
    QApplication::processEvents();

    QWidget* warmupPage = nullptr;
    for (QWidget* child : m_w->gameDetailsPage()->parentWidget()->findChildren<QWidget*>(Qt::FindDirectChildrenOnly)) {
        if (QByteArray(child->metaObject()->className()) == "WarmupPage")
            warmupPage = child;
    }
    QVERIFY(warmupPage);
    QStringList shown;
    for (const QAbstractButton* b : warmupPage->findChildren<QAbstractButton*>()) {
        if (b->isVisibleTo(warmupPage) && b->isEnabled())
            shown << b->text();
    }
    QStringList labels;
    for (const QLabel* l : warmupPage->findChildren<QLabel*>()) {
        if (l->isVisibleTo(warmupPage))
            labels << l->text();
    }
    const QString page = labels.join(QLatin1Char('\n'));
    // a crash has no done line, so the card says where it stopped rather than claiming a total
    QVERIFY2(page.contains(QLatin1String("stopped in bound pipelines at 2,180 of 3,120")), qPrintable(page));
    QVERIFY2(page.contains(QLatin1String("XSEmu Core exited with code 3")), qPrintable(page));
    QVERIFY2(page.contains(QLatin1String("Continue goes on from where this pass stopped")), qPrintable(page));
    // Continue, Play and a full pass are all offered, and nothing is stuck: no Cancel, no running bar
    QVERIFY2(shown.contains(QStringLiteral("Continue")), qPrintable(shown.join(QLatin1Char('|'))));
    QVERIFY2(shown.contains(QStringLiteral("Play Signal Garden")), qPrintable(shown.join(QLatin1Char('|'))));
    QVERIFY2(!shown.contains(QStringLiteral("Cancel")), qPrintable(shown.join(QLatin1Char('|'))));
    QVERIFY(m_s->gate.isFree());

    // the same for a pass the 20-minute budget stopped: Continue carries on, and a full pass is offered
    // because that is the one result a full pass answers
    run.result = WarmupRun::Result::StoppedPartWay;
    run.left = 3120 - 2180;
    m_s->settings.clearRecentWarmups();
    m_s->settings.addRecentWarmup(run);
    m_s->warmup.simulateForScreenshot(WarmupController::State::StoppedPartWay, garden, progress, {}, run);
    QApplication::processEvents();
    shown.clear();
    labels.clear();
    for (const QAbstractButton* b : warmupPage->findChildren<QAbstractButton*>()) {
        if (b->isVisibleTo(warmupPage) && b->isEnabled())
            shown << b->text();
    }
    for (const QLabel* l : warmupPage->findChildren<QLabel*>()) {
        if (l->isVisibleTo(warmupPage))
            labels << l->text();
    }
    const QString stopped = labels.join(QLatin1Char('\n'));
    QVERIFY2(stopped.contains(QStringLiteral("2,180 built · 940 left")), qPrintable(stopped));
    QVERIFY2(shown.contains(QStringLiteral("Continue")), qPrintable(shown.join(QLatin1Char('|'))));
    QVERIFY2(shown.contains(QStringLiteral("Full pass")), qPrintable(shown.join(QLatin1Char('|'))));
    QVERIFY2(shown.contains(QStringLiteral("Play Signal Garden")), qPrintable(shown.join(QLatin1Char('|'))));

    // Continue runs the pass that stopped: this one was a full pass, so the pass it starts is full too
    // (the budgeted one it would otherwise start filters stale pipelines and has a time limit)
    run.full = true;
    m_s->settings.clearRecentWarmups();
    m_s->settings.addRecentWarmup(run);
    m_s->warmup.simulateForScreenshot(WarmupController::State::StoppedPartWay, garden, progress, {}, run);
    QApplication::processEvents();
    QAbstractButton* cont = nullptr;
    for (QAbstractButton* b : warmupPage->findChildren<QAbstractButton*>()) {
        if (b->isVisibleTo(warmupPage) && b->text() == QLatin1String("Continue"))
            cont = b;
    }
    QVERIFY(cont);
    cont->click();
    QTRY_VERIFY_WITH_TIMEOUT(m_s->warmup.isActive(), 10000);
    QVERIFY2(m_s->warmup.progress().full, "Continue kept the pass the stop belonged to");
    m_s->warmup.cancel();
    QTRY_VERIFY_WITH_TIMEOUT(!m_s->warmup.isActive(), 20000);

    // the idle card's Continue is the same promise: it is the warm-up button with another label, and
    // it too must run the pass that stopped rather than a budgeted one
    QComboBox* games = warmupPage->findChild<QComboBox*>();
    QVERIFY(games);
    const QString idleTitle = games->currentData().toString();
    QVERIFY(!idleTitle.isEmpty());
    WarmupRun idleRun = run;
    idleRun.titleId = idleTitle;
    m_s->settings.clearRecentWarmups();
    m_s->settings.addRecentWarmup(idleRun);
    m_s->warmup.simulateForScreenshot(WarmupController::State::Idle, Game{}, WarmupController::Progress{});
    QApplication::processEvents();
    QAbstractButton* idleContinue = nullptr;
    for (QAbstractButton* b : warmupPage->findChildren<QAbstractButton*>()) {
        if (b->isVisibleTo(warmupPage) && b->isEnabled() && b->text().startsWith(QLatin1String("Continue")))
            idleContinue = b;
    }
    QVERIFY2(idleContinue, "the idle card offers Continue for a pass that stopped");
    idleContinue->click();
    QTRY_VERIFY_WITH_TIMEOUT(m_s->warmup.isActive(), 10000);
    QVERIFY2(m_s->warmup.progress().full, "the idle Continue kept the pass the stop belonged to");
    m_s->warmup.cancel();
    QTRY_VERIFY_WITH_TIMEOUT(!m_s->warmup.isActive(), 20000);
}

// The quality preset row of Per-game overrides: choosing one stores it, shows what it sets, and
// hands LaunchConfig the two switches and the title budget; Default takes both back.
void TestInGame::consolePresetPinnedForDexNom()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("device_type"), QStringLiteral("lockhart"));
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("runner"), QStringLiteral("victory-dexnom"));
    m_w->showGameDetails(garden);
    QApplication::processEvents();

    SegmentedControl* console = nullptr;
    for (SegmentedControl* seg : m_w->gameDetailsPage()->findChildren<SegmentedControl*>()) {
        if (seg->items().contains(QStringLiteral("Series S")) && seg->items().contains(QStringLiteral("Series X")))
            console = seg;
    }
    QVERIFY2(console, "Game details has a console row");
    QCOMPARE(console->currentIndex(), 2);
    QVERIFY(!console->isItemEnabled(1));
    QVERIFY(console->isItemEnabled(2));
    bool note = false;
    for (QLabel* label : m_w->gameDetailsPage()->findChildren<QLabel*>()) {
        if (label->isVisible() && label->text().contains(QStringLiteral("supports Series X only")))
            note = true;
    }
    QVERIFY2(note, "the console row says why it is pinned");
    // showing the pin never writes an override
    QCOMPARE(m_s->settings.gameOverrides(garden.titleId()).value(QStringLiteral("device_type")).toString(), QStringLiteral("lockhart"));

    // another runner brings the saved Series S back
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("runner"), QStringLiteral("kelvaroq"));
    QApplication::processEvents();
    // the saved Series S now shows as the default console, and every segment is choosable again
    QCOMPARE(console->currentIndex(), 0);
    QVERIFY(console->isItemEnabled(1));
    QVERIFY(console->isItemEnabled(2));
    QCOMPARE(LaunchConfig::chosenDeviceType(m_s->settings, garden.titleId()), QStringLiteral("lockhart"));
}

// The action bar has one line and a fixed height: a long runner name must not push the pre-cache
// button's text out of its frame or the runs-with picker under its own chevron.
// The cards on the details page, widest first: a layout failure that names what did not fit says
// more than the two the assertion happens to look at.
static QString widestCards(const QWidget* page)
{
    QList<QPair<int, QString>> cards;
    for (const QWidget* w : page->findChildren<QWidget*>(QString(), Qt::FindChildrenRecursively)) {
        const QString cls = QString::fromLatin1(w->metaObject()->className());
        if (!w->isVisible() || !(cls.startsWith(QStringLiteral("Shell")) || cls.endsWith(QStringLiteral("Card"))))
            continue;
        const int min = w->minimumSizeHint().width();
        QString title;
        for (const QLabel* child : w->findChildren<QLabel*>(QString(), Qt::FindDirectChildrenOnly)) {
            if (child->isVisible() && !child->text().isEmpty()) {
                title = child->text();
                break;
            }
        }
        if (min > 0)
            cards.append({min, QStringLiteral("%1(%2)=%3").arg(cls, title.left(18)).arg(min)});
    }
    std::sort(cards.begin(), cards.end(), [](const auto& a, const auto& b) { return a.first > b.first; });
    QStringList out;
    for (int i = 0; i < qMin(4, cards.size()); ++i)
        out << cards[i].second;
    return out.join(QLatin1Char(' '));
}

void TestInGame::aCompactButtonKeepsItsLabelInTheTooltip()
{
    // The bar's stages reapply on every refresh, and a refresh also reassigns the buttons' tooltips
    // (an empty one is a real state, meaning the button needs no explanation). The icon-only button
    // must still explain itself afterwards, so the fallback is part of setCompact, not a one-off.
    Button b(QStringLiteral("Pre-cache"), Button::Variant::Secondary, Button::Size::Small, QStringLiteral("download"));
    b.setCompact(true);
    QVERIFY(b.isCompact());
    QCOMPARE(b.toolTip(), QStringLiteral("Pre-cache"));
    b.setToolTip({});
    b.setCompact(true);
    QCOMPARE(b.toolTip(), QStringLiteral("Pre-cache"));
    b.setCompact(false);
    QVERIFY(!b.isCompact());
    QVERIFY2(b.toolTip().isEmpty(), "the label is visible again, so the tooltip it stood in for goes");
}

void TestInGame::actionBarFitsTheSmallestWindow()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("runner"), QStringLiteral("victory-dexnom"));
    m_w->showGameDetails(garden);
    QApplication::processEvents();

    Button* precache = nullptr;
    for (Button* b : m_w->gameDetailsPage()->findChildren<Button*>()) {
        if (b->isVisible() && b->text() == QStringLiteral("Pre-cache"))
            precache = b;
    }
    QVERIFY2(precache, "the runner's pre-cache button says Pre-cache, not the runner's whole name");
    QVERIFY2(precache->toolTip().contains(QStringLiteral("DexNom fork")), qPrintable(precache->toolTip()));
    RunsWithSelector* picker = m_w->gameDetailsPage()->runsWith();
    QVERIFY(picker);
    QVERIFY2(picker->minimumSizeHint().width() < picker->sizeHint().width(), "the picker can give up room to its name");

    // the smallest window the launcher allows: every bar control still fits inside its own frame
    m_w->resize(960, 700);
    // the details page's scroll area re-lays its contents out on the pass after the window's own resize
    QWidget* contents = m_w->gameDetailsPage()->findChild<QWidget*>(QStringLiteral("scrollContents"));
    QVERIFY(contents);
    QTRY_VERIFY2_WITH_TIMEOUT(contents->width() <= m_w->gameDetailsPage()->width(),
                              qPrintable(QStringLiteral("the details content needs %1 px, the page has %2").arg(contents->width()).arg(m_w->gameDetailsPage()->width())), 2000);
    QVERIFY2(precache->width() >= precache->sizeHint().width(), qPrintable(QStringLiteral("%1 of %2").arg(precache->width()).arg(precache->sizeHint().width())));
    QVERIFY2(precache->mapTo(m_w.get(), QPoint(precache->width(), 0)).x() <= m_w->width(), "the pre-cache button stays inside the window");
    QVERIFY2(picker->width() >= picker->minimumSizeHint().width(), qPrintable(QStringLiteral("%1 of %2").arg(picker->width()).arg(picker->minimumSizeHint().width())));
    QVERIFY2(picker->mapTo(m_w.get(), QPoint(picker->width(), 0)).x() <= m_w->width(), "the runs-with picker stays inside the window");

    // the cards stack under the bar at this width, and sit in two columns again on a wide window
    auto* gameCard = m_w->gameDetailsPage()->findChild<QWidget*>(QStringLiteral("gameCard"));
    auto* cacheCard = m_w->gameDetailsPage()->findChild<QWidget*>(QStringLiteral("cacheCard"));
    QVERIFY(gameCard && cacheCard);
    QCOMPARE(gameCard->mapTo(m_w->gameDetailsPage(), QPoint()).x(), cacheCard->mapTo(m_w->gameDetailsPage(), QPoint()).x());
    m_w->resize(1900, 900);
    QTRY_VERIFY_WITH_TIMEOUT(contents->width() <= m_w->gameDetailsPage()->width(), 2000);
    QTRY_VERIFY2_WITH_TIMEOUT(cacheCard->mapTo(m_w->gameDetailsPage(), QPoint()).x() > gameCard->mapTo(m_w->gameDetailsPage(), QPoint()).x(),
                              qPrintable(QStringLiteral("two columns on a wide window: page %1, columns %2, widest cards %3")
                                             .arg(m_w->gameDetailsPage()->width())
                                             .arg(m_w->gameDetailsPage()->findChild<QWidget*>(QStringLiteral("detailsColumns"))->minimumSizeHint().width())
                                             .arg(widestCards(m_w->gameDetailsPage()))),
                              2000);
    QVERIFY2(picker->mapTo(m_w.get(), QPoint(picker->width(), 0)).x() <= m_w->width(), "the bar still fits at 1900");
    m_w->resize(1280, 800);
}

// Every shipped page feature has a surface in the redesigned pages: the DexNom pin on the runner
// card, the picker line and the first-run list; the runner's own per-game option card; the update
// check and last-check line on Runners, the update badge and Versions control on each card; the
// save location cards on Saves.
void TestInGame::shippedDesignSurfaces()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("runner"), QStringLiteral("victory-dexnom"));
    m_w->showPage(Page::Runners);
    QApplication::processEvents();

    QWidget* dexnom = m_w->findChild<QWidget*>(QStringLiteral("runner-victory-dexnom"));
    QVERIFY(dexnom);
    auto* console = dexnom->findChild<Badge*>(QStringLiteral("runnerConsole"));
    QVERIFY2(console && console->isVisibleTo(dexnom), "the IX Series X pin is on the runner card");
    QCOMPARE(console->text(), QStringLiteral("Series X only"));
    QVERIFY2(m_w->findChild<QAbstractButton*>(QStringLiteral("checkRunnerUpdates")), "Check for updates is on Runners");
    QVERIFY2(m_w->findChild<QLabel*>(QStringLiteral("runnerUpdateChecked")), "the last-check line is on Runners");
    QVERIFY2(dexnom->findChild<QWidget*>(QStringLiteral("runnerUpdateVerify")), "each card can show an update badge");
    QVERIFY2(dexnom->findChild<QWidget*>(QStringLiteral("versions-") + QStringLiteral("victory-dexnom")), "each card has a Versions control");
    auto* options = m_w->findChild<QWidget*>(QStringLiteral("option-coolfox-ambient"));
    QVERIFY2(options, "a fork's own switches are on its card");

    // the first-run runner list carries the same pin
    FirstLaunchPage quick(*m_s);
    quick.setStep(FirstLaunchPage::RunnerStep);
    quick.resize(1100, 760);
    quick.show();
    auto* quickConsole = quick.findChild<Badge*>(QStringLiteral("runnerConsole"));
    QVERIFY2(quickConsole && quickConsole->isVisibleTo(&quick), "the first-run list says Series X only");

    // and so does the runs-with line on the game's details
    m_w->showGameDetails(garden);
    QApplication::processEvents();
    RunsWithSelector* picker = m_w->gameDetailsPage()->runsWith();
    picker->openPicker();
    QWidget* row = m_w->findChild<QWidget*>(QStringLiteral("runsWith-victory-dexnom"));
    QVERIFY(row && row->isVisible());
    bool pinnedLine = false;
    for (QLabel* label : row->findChildren<QLabel*>())
        pinnedLine = pinnedLine || (label->isVisible() && label->text().contains(QStringLiteral("Series X only")));
    QVERIFY2(pinnedLine, "the picker line says Series X only");
    QTest::keyClick(m_w.get(), Qt::Key_Escape);

    // the runner's own per-game choices are rows of Per-game overrides on Game details (#85)
    m_s->settings.setGameOverride(garden.titleId(), QStringLiteral("runner"), QStringLiteral("victory-nvidia"));
    QTRY_VERIFY_WITH_TIMEOUT(m_w->gameDetailsPage()->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps")), 5000);
    QVERIFY(m_w->gameDetailsPage()->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps"))->isVisibleTo(m_w->gameDetailsPage()));
}

void TestInGame::qualityPresetsShowAndApply()
{
    qputenv("XSEMU_QUALITY_PRESETS", "1"); // the test stands in for a Core that reads the switches
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_w->showGameDetails(garden);
    QApplication::processEvents();

    SegmentedControl* preset = nullptr;
    for (SegmentedControl* seg : m_w->gameDetailsPage()->findChildren<SegmentedControl*>()) {
        if (seg->items().contains(QStringLiteral("Quality")))
            preset = seg;
    }
    QVERIFY2(preset, "Game details has a quality preset row");
    QCOMPARE(preset->currentIndex(), 0);

    const QString id = garden.titleId();
    preset->setCurrentIndex(1); // Quality
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(QStringLiteral("qualityPreset")).toString(), QStringLiteral("quality"));
    QCOMPARE(LaunchConfig::titleValues(m_s->settings, id).value(QStringLiteral("title_memory_mb")).toLongLong(), 8192);
    const QProcessEnvironment env = LaunchConfig::runEnvironment(QProcessEnvironment(), m_s->settings, id);
    QCOMPARE(env.value(QStringLiteral("XCL_UPSCALER")), QStringLiteral("dlss"));
    QCOMPARE(env.value(QStringLiteral("XCL_DLSS_MODE")), QStringLiteral("quality"));
    QString note;
    for (const Label* label : m_w->gameDetailsPage()->findChildren<Label*>()) {
        if (label->text().contains(QStringLiteral("XCL_DLSS_MODE=quality")))
            note = label->text();
    }
    QVERIFY2(!note.isEmpty(), "the active preset names the switches it sets");

    preset->setCurrentIndex(0); // Default (blit)
    QTRY_VERIFY(!m_s->settings.gameOverrides(id).contains(QStringLiteral("qualityPreset")));
    // the budget the preset wrote goes back to the standard one
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(QStringLiteral("title_memory_mb")).toLongLong(), 0);
    QCOMPARE(LaunchConfig::titleValues(m_s->settings, id).value(QStringLiteral("title_memory_mb")).toLongLong(), 0);
    QVERIFY(!LaunchConfig::runEnvironment(QProcessEnvironment(), m_s->settings, id).contains(QStringLiteral("XCL_UPSCALER")));
    QVERIFY(!LaunchConfig::runEnvironment(QProcessEnvironment(), m_s->settings, id).contains(QStringLiteral("XCL_DLSS_MODE")));
    QString cleared;
    for (const Label* label : m_w->gameDetailsPage()->findChildren<Label*>()) {
        if (label->text().contains(QStringLiteral("XCL_UPSCALER and XCL_DLSS_MODE unset")))
            cleared = label->text();
    }
    QVERIFY2(!cleared.isEmpty(), "Default says the switches are unset");

    // Use defaults takes the preset, and the budget it wrote, with everything else
    preset->setCurrentIndex(2); // Balanced
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(QStringLiteral("qualityPreset")).toString(), QStringLiteral("balanced"));
    QAbstractButton* reset = nullptr;
    for (QAbstractButton* b : m_w->gameDetailsPage()->findChildren<QAbstractButton*>()) {
        if (b->isVisibleTo(m_w->gameDetailsPage()) && b->text() == QLatin1String("Use defaults"))
            reset = b;
    }
    QVERIFY2(reset, "Per-game overrides has a Use defaults button");
    reset->click();
    QTRY_VERIFY(!m_s->settings.gameOverrides(id).contains(QStringLiteral("qualityPreset")));
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(QStringLiteral("title_memory_mb")).toLongLong(), 0);
    QVERIFY(!LaunchConfig::runEnvironment(QProcessEnvironment(), m_s->settings, id).contains(QStringLiteral("XCL_DLSS_MODE")));
    qunsetenv("XSEMU_QUALITY_PRESETS");
}

// No Core build reads XCL_UPSCALER or XCL_DLSS_MODE, so the row is disabled and a stored choice
// applies neither switch nor a smaller title budget.
void TestInGame::qualityPresetsOffWithoutCore()
{
    qunsetenv("XSEMU_QUALITY_PRESETS");
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    const QString id = garden.titleId();
    m_s->settings.setGameOverride(id, QStringLiteral("qualityPreset"), QStringLiteral("performance"));
    m_w->showGameDetails(garden);
    QApplication::processEvents();

    SegmentedControl* preset = nullptr;
    for (SegmentedControl* seg : m_w->gameDetailsPage()->findChildren<SegmentedControl*>()) {
        if (seg->items().contains(QStringLiteral("Quality")))
            preset = seg;
    }
    QVERIFY2(preset, "Game details has a quality preset row");
    QVERIFY2(!preset->isEnabled(), "the row stays off until Core reads the switches");
    QVERIFY(!LaunchConfig::qualityPreset(m_s->settings, id));
    QVERIFY(!LaunchConfig::runEnvironment(QProcessEnvironment(), m_s->settings, id).contains(QStringLiteral("XCL_UPSCALER")));
    QVERIFY(!LaunchConfig::titleValues(m_s->settings, id).contains(QStringLiteral("title_memory_mb")));
}

// The runner's own choices for this game (RunnerSpec::settings) get a row each on Game details, for
// the runner the game runs with only; the choice is stored in the game's overrides, Default clears
// it, and a runner that takes none leaves the card away. XSEmu Core's own keys stay where they are.
void TestInGame::runnerChoicesArePerGame()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    m_w->showGameDetails(garden);
    QApplication::processEvents();
    const QString id = garden.titleId();
    GameDetailsPage* page = m_w->gameDetailsPage();
    QVERIFY2(!page->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps")), "Core takes no runner choices");

    // VIctory-NVIDIA takes a frame cap for one game, and nothing is chosen until the player chooses
    m_s->settings.setGameOverride(id, QStringLiteral("runner"), QStringLiteral("victory-nvidia"));
    QTRY_VERIFY_WITH_TIMEOUT(page->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps")), 5000);
    SegmentedControl* fps = page->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps"));
    QVERIFY2(fps->isVisibleTo(page), "the runner's card is shown with its row");
    QCOMPARE(fps->currentIndex(), 0);
    QVERIFY2(fps->items().first().startsWith(QStringLiteral("Default")), qPrintable(fps->items().join(QLatin1Char('|'))));
    const int sixty = fps->items().indexOf(QStringLiteral("60"));
    QVERIFY(sixty > 0);
    fps->setCurrentIndex(sixty);
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(QStringLiteral("fps")).toString(), QStringLiteral("16667"));
    QTRY_COMPARE(fps->currentIndex(), sixty);

    // its Default takes the choice out of the game's overrides
    fps->setCurrentIndex(0);
    QTRY_VERIFY(!m_s->settings.gameOverrides(id).contains(QStringLiteral("fps")));

    // a runner whose pin offers no switch of its own leaves the card empty again
    m_s->settings.setGameOverride(id, QStringLiteral("runner"), QStringLiteral("kelvaroq"));
    QTRY_VERIFY_WITH_TIMEOUT(!page->findChild<SegmentedControl*>(QStringLiteral("runnerSetting-fps")), 5000);
    QVERIFY2(!m_s->settings.gameOverrides(id).contains(QStringLiteral("fps")), "another runner's choice is left as it was");
}

// A long display name must not impose its whole width on the Library hero: its actions sit in the
// same row, and the page's horizontal scrollbar is off.
void TestInGame::longHeroNameKeepsItsActionsInside()
{
    QWidget host;
    auto* column = new QVBoxLayout(&host);
    column->setContentsMargins(0, 0, 0, 0);
    auto* hero = new GameHero(QSize(56, 70), &host);
    column->addWidget(hero);
    auto* play = new Button(QStringLiteral("Play"), Button::Variant::Primary, Button::Size::Small);
    hero->addAction(play);
    hero->setGame(QStringLiteral("The Long Quiet Between Lighthouses And The Coastline Drive At Night With A Very Long Name"),
                  QPixmap(56, 70), {});
    host.resize(520, 220);
    host.show();
    QApplication::processEvents();
    QVERIFY(play->isVisible());
    QVERIFY2(play->mapTo(&host, QPoint(play->width(), 0)).x() <= host.width(), "the action stays inside the row");
    // the page can be 520 wide: the hero must not force the scroll content wider than that
    QVERIFY2(hero->minimumSizeHint().width() <= 520, qPrintable(QString::number(hero->minimumSizeHint().width())));
}

// The caption of every row of Per-game overrides whose control shows, in order. A control that
// shows without its caption fails the test: that is how the rows lost their labels on a runner's
// game (the rows were hidden by their captions alone).
QStringList TestInGame::overrideCaptions() const
{
    GameDetailsPage* page = m_w->gameDetailsPage();
    QWidget* card = page->findChild<QWidget*>(QStringLiteral("overridesCard"));
    if (!card)
        return {QStringLiteral("no card")};
    QStringList out;
    for (QGridLayout* grid : card->findChildren<QGridLayout*>()) {
        // each row's single-column cells (the hairlines and headings span both columns)
        QMap<int, QWidget*> captions;
        QMap<int, QWidget*> controls;
        for (int i = 0; i < grid->count(); ++i) {
            int row = 0, column = 0, rows = 0, columns = 0;
            grid->getItemPosition(i, &row, &column, &rows, &columns);
            if (columns == 1 && grid->itemAt(i)->widget())
                (column == 0 ? captions : controls).insert(row, grid->itemAt(i)->widget());
        }
        for (auto it = controls.cbegin(); it != controls.cend(); ++it) {
            QWidget* control = it.value();
            if (!(qobject_cast<SegmentedControl*>(control) || qobject_cast<QLineEdit*>(control)) || !control->isVisibleTo(page))
                continue;
            auto* label = qobject_cast<QLabel*>(captions.value(it.key()));
            out << (label && label->isVisibleTo(page) && !label->text().isEmpty() ? label->text() : QStringLiteral("<no caption>"));
        }
    }
    return out;
}

// Per-game overrides shows what the game's runner takes, every row with its caption: the console
// and the Core's settings for the XSEmu Core; the console and the runner's own switches and choices
// for a runner, with nothing that says it is not in the Core yet.
void TestInGame::overrideRowsFollowTheRunner()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    const QString id = garden.titleId();
    m_w->showGameDetails(garden);
    QApplication::processEvents();
    GameDetailsPage* page = m_w->gameDetailsPage();
    const auto notInBuild = [page] {
        for (QLabel* label : page->findChildren<QLabel*>()) {
            if (label->isVisibleTo(page) && label->text().contains(QStringLiteral("Not in this XSEmu Core build")))
                return true;
        }
        return false;
    };

    QStringList captions = overrideCaptions();
    QVERIFY2(!captions.contains(QStringLiteral("<no caption>")), qPrintable(captions.join(QLatin1Char('|'))));
    QCOMPARE(captions.value(0), QStringLiteral("Console"));
    QVERIFY2(captions.contains(QStringLiteral("Ray tracing")), qPrintable(captions.join(QLatin1Char('|'))));

    for (const char* runnerId : {"sandbar", "kelvaroq", "victory-nvidia"}) {
        const RunnerSpec* runner = Runners::find(QLatin1String(runnerId));
        QVERIFY(runner);
        m_s->settings.setGameOverride(id, QStringLiteral("runner"), runner->id);
        QStringList want{QStringLiteral("Console")};
        for (const RunnerSpec::Option& option : runner->options)
            want << option.label;
        for (const RunnerSpec::Setting& setting : runner->settings)
            want << setting.label;
        QTRY_COMPARE_WITH_TIMEOUT(overrideCaptions(), want, 5000);
        QVERIFY2(!notInBuild(), runnerId);
        auto* coreRow = page->findChild<SegmentedControl*>(QStringLiteral("coreSetting-gpu.raytracing"));
        QVERIFY2(!coreRow || !coreRow->isVisibleTo(page), runnerId);
    }
}

// A runner's switch is set on the Runners page for every game and on Game details for one game:
// Default there is the Runners page's choice, and the game's own choice reaches its runs only.
void TestInGame::runnerSwitchesArePerGame()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    const QString id = garden.titleId();
    const RunnerSpec* larp = Runners::find(QStringLiteral("larp"));
    QVERIFY(larp);
    m_s->settings.setGameOverride(id, QStringLiteral("runner"), larp->id);
    m_w->showGameDetails(garden);
    GameDetailsPage* page = m_w->gameDetailsPage();
    QTRY_VERIFY_WITH_TIMEOUT(page->findChild<SegmentedControl*>(QStringLiteral("runnerOption-skipIntro")), 5000);
    SegmentedControl* skip = page->findChild<SegmentedControl*>(QStringLiteral("runnerOption-skipIntro"));
    QCOMPARE(skip->items(), (QStringList{QStringLiteral("Default (On)"), QStringLiteral("On"), QStringLiteral("Off")}));
    QCOMPARE(skip->currentIndex(), 0);

    const auto tokens = larp->tokens(garden.folder, QDir(garden.folder).filePath(garden.exe), id, QStringLiteral("lockhart"), 0);
    const auto args = [&] { return larp->runArguments(tokens, m_s->settings.runnerOptions(larp->id, id), m_s->settings.gameOverrides(id)); };
    QVERIFY2(args().contains(QStringLiteral("-skipToIIS")), qPrintable(args().join(QLatin1Char(' '))));

    // Off for this game: kept with the game, and its runs leave the switch out
    skip->setCurrentIndex(2);
    QTRY_COMPARE(m_s->settings.gameOverrides(id).value(AppSettings::gameOptionKey(larp->id, QStringLiteral("skipIntro"))), QVariant(false));
    QVERIFY2(!args().contains(QStringLiteral("-skipToIIS")), qPrintable(args().join(QLatin1Char(' '))));
    QVERIFY2(m_s->settings.runnerOptions(larp->id).isEmpty(), "the Runners page's choice is left as it was");

    // Default follows the Runners page
    skip->setCurrentIndex(0);
    QTRY_VERIFY(!m_s->settings.gameOverrides(id).contains(AppSettings::gameOptionKey(larp->id, QStringLiteral("skipIntro"))));
    m_s->settings.setRunnerOption(larp->id, QStringLiteral("skipIntro"), false);
    QTRY_COMPARE(skip->items().value(0), QStringLiteral("Default (Off)"));
    QVERIFY(!args().contains(QStringLiteral("-skipToIIS")));
    skip->setCurrentIndex(1);
    QTRY_VERIFY(args().contains(QStringLiteral("-skipToIIS")));
}

// The XSEmu Core's settings for one game go into its core-settings.toml, which the Core reads at
// start: ray tracing before any Core has sent its schema, then every setting the schema declares
// but the console and the overlay at start (the launcher's rows) and the synthetic title's. Default
// takes the line out of the file.
void TestInGame::coreSettingsArePerGame()
{
    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    QTRY_VERIFY_WITH_TIMEOUT(m_s->library.game(garden.titleId()).isValid(), 10000);
    const QString id = garden.titleId();
    m_w->showGameDetails(garden);
    QApplication::processEvents();
    GameDetailsPage* page = m_w->gameDetailsPage();
    const TitleConfig file(Paths::coreSettingsToml(id));

    SegmentedControl* rt = page->findChild<SegmentedControl*>(QStringLiteral("coreSetting-gpu.raytracing"));
    QVERIFY2(rt && rt->isVisibleTo(page), "ray tracing is offered before the Core has sent its schema");
    QCOMPARE(rt->items(), (QStringList{QStringLiteral("Default (Off)"), QStringLiteral("On"), QStringLiteral("Off")}));
    rt->setCurrentIndex(1);
    QTRY_COMPARE(file.value(QStringLiteral("gpu.raytracing")), QVariant(true));
    rt->setCurrentIndex(0);
    QTRY_VERIFY(!file.contains(QStringLiteral("gpu.raytracing")));

    // the schema a Core sent replaces the stand-in
    QJsonArray schema = GameOverrides::fallbackCoreSchema();
    for (const char* entry : {R"({"id":"present.frame_cap","group":"Present","label":"Frame cap","help":"0: no cap.","apply":"live","default":0,"type":"int","min":0,"max":360,"unit":"fps"})",
                              R"({"id":"audio.output","group":"Audio","label":"Output","help":"","apply":"restart","default":"wasapi","type":"choice","options":["wasapi","null"]})",
                              R"({"id":"console.profile","group":"System","label":"Console","help":"","apply":"restart","default":"series_s","type":"choice","options":["series_s","series_x"]})",
                              R"({"id":"harness.title","group":"Harness","label":"Synthetic title","help":"","apply":"restart","default":false,"type":"bool"})",
                              R"({"id":"overlay.open","group":"Overlay","label":"Open at start","help":"","apply":"restart","default":false,"type":"bool"})"})
        schema.append(QJsonDocument::fromJson(entry).object());
    m_s->settings.setCoreSettingsSchema(schema);
    QTRY_VERIFY_WITH_TIMEOUT(page->findChild<QLineEdit*>(QStringLiteral("coreSetting-present.frame_cap")), 5000);
    QCOMPARE(overrideCaptions(), (QStringList{QStringLiteral("Console"), QStringLiteral("Overlay at start"), QStringLiteral("Quality preset"),
                                              QStringLiteral("Ray tracing"),
                                              QStringLiteral("Frame cap"), QStringLiteral("Output")}));

    QLineEdit* cap = page->findChild<QLineEdit*>(QStringLiteral("coreSetting-present.frame_cap"));
    QCOMPARE(cap->placeholderText(), QStringLiteral("Default (0 fps)"));
    cap->setText(QStringLiteral("500"));
    emit cap->editingFinished();
    QTRY_COMPARE(file.value(QStringLiteral("present.frame_cap")).toLongLong(), 360); // clamped into its range
    cap->setText({});
    emit cap->editingFinished();
    QTRY_VERIFY(!file.contains(QStringLiteral("present.frame_cap")));

    SegmentedControl* output = page->findChild<SegmentedControl*>(QStringLiteral("coreSetting-audio.output"));
    QVERIFY(output);
    output->setCurrentIndex(output->items().indexOf(QStringLiteral("null")));
    QTRY_COMPARE(file.value(QStringLiteral("audio.output")).toString(), QStringLiteral("null"));

    // a value F3 saved shows as the game's choice, and Use defaults takes it away with the rest
    QVERIFY(TitleConfig(Paths::coreSettingsToml(id)).set(QStringLiteral("gpu.raytracing"), true));
    m_s->settings.setGameOverride(id, QStringLiteral("overlay"), true);
    QTRY_COMPARE(rt->currentIndex(), 1);
    Button* reset = nullptr;
    for (Button* b : page->findChildren<Button*>()) {
        if (b->isVisibleTo(page) && b->text() == QLatin1String("Use defaults"))
            reset = b;
    }
    QVERIFY(reset);
    reset->click();
    QTRY_VERIFY(!file.contains(QStringLiteral("gpu.raytracing")));
    QVERIFY(!file.contains(QStringLiteral("audio.output")));
    QVERIFY(!m_s->settings.gameOverrides(id).contains(QStringLiteral("overlay")));
    QTRY_COMPARE(rt->currentIndex(), 0);
}

int main(int argc, char** argv)
{
    QApplication::setAttribute(Qt::AA_DontCreateNativeWidgetSiblings);
    QApplication app(argc, argv);
    QApplication::setApplicationName(QStringLiteral("XSEmuLauncherTest"));
    TestInGame t;
    return QTest::qExec(&t, argc, argv);
}

#include "tst_ingame.moc"
