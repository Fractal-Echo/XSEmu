// A runner whose build output has VIctory (DexNom)'s real layout, installed the way the user did it:
// a first build that fails, then one that succeeds. Every surface that shows a runner's install
// state is read right after the install finishes and again after a restart (new Services).
#include "DevFixtures.h"
#include "Library.h"
#include "Paths.h"
#include "Runner.h"
#include "RunnerManager.h"
#include "app/Services.h"
#include "pages/GameDetailsPage.h"
#include "pages/RunnerUi.h"
#include "pages/RunsWithPicker.h"
#include "pages/ShareSettingsDialog.h"
#include "shell/LaunchErrors.h"
#include "shell/MainWindow.h"
#include "theme/Theme.h"
#include "widgets/Badge.h"
#include "widgets/Dialog.h"

#include <QAbstractButton>
#include <QApplication>
#include <QClipboard>
#include <QComboBox>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLabel>
#include <QProcess>
#include <QRegularExpression>
#include <QScopeGuard>
#include <QScrollArea>
#include <QScrollBar>
#include <QSignalSpy>
#include <QStandardPaths>
#include <QTemporaryDir>
#include <QTest>
#include <QUrl>

#include <algorithm>
#include <utility>

namespace {

const QString kId = QStringLiteral("victory-dexnom");

bool run(const QString& program, const QStringList& args, const QString& dir)
{
    QProcess p;
    p.setWorkingDirectory(dir);
    p.start(program, args);
    return p.waitForFinished(30000) && p.exitStatus() == QProcess::NormalExit && p.exitCode() == 0;
}

// Every label and badge text a person can see under root.
QStringList shown(const QWidget* root)
{
    QStringList out;
    for (const QLabel* l : root->findChildren<QLabel*>()) {
        if (l->isVisibleTo(root) && !l->text().isEmpty())
            out << l->text();
    }
    for (const Badge* b : root->findChildren<Badge*>()) {
        if (b->isVisibleTo(root) && !b->text().isEmpty())
            out << b->text();
    }
    return out;
}

bool anyContains(const QStringList& texts, const QString& needle)
{
    for (const QString& t : texts) {
        if (t.contains(needle, Qt::CaseInsensitive))
            return true;
    }
    return false;
}

}

class TestRunnerState : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void dexnomReadsInstalledEverywhere();
    void changeLocationWaitsForItsRuns();
    void leftOverFilesOfferReinstallAndUninstall();
    void coolfoxAmbientSwitchIsOnByDefault();
    void the7900xtxPinIsFetchedFromSourcesThatExist();
    void precacheCapabilitiesMatchInCardsAndWarmupPicker();
    void shareDefaultsKeepsItsActionsWhenTheBodyScrolls();
    void launchErrorKeepsItsTitleAndActions();
    void runnerPickerKeepsItsRowsAndActionsInBounds();
    void warmupNamesTheInstalledCopyNotThePin();

private:
    struct Surfaces {
        QStringList card, details, picker, warmup;
    };
    Surfaces surfaces(Services& s, MainWindow& w);
    Game game() const;

    QTemporaryDir m_dir;
    QString m_commit;
};

void TestRunnerState::initTestCase()
{
    QStandardPaths::setTestModeEnabled(true);
    qputenv("XSEMU_RUNNERS_DIR", m_dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XSEMU_LAUNCHER_DATA", m_dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XCL_DATA_ROOT", m_dir.filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("XCL_DXIL_CACHE", m_dir.filePath(QStringLiteral("dxil")).toUtf8());
    if (QStandardPaths::findExecutable(QStringLiteral("git")).isEmpty())
        QSKIP("needs git");

    const QString repo = m_dir.filePath(QStringLiteral("repo"));
    QVERIFY(QDir().mkpath(repo));
    QFile readme(QDir(repo).filePath(QStringLiteral("Cargo.toml")));
    QVERIFY(readme.open(QIODevice::WriteOnly));
    readme.write("[workspace]\n");
    readme.close();
    const QStringList id = {QStringLiteral("-c"), QStringLiteral("user.name=t"), QStringLiteral("-c"), QStringLiteral("user.email=t@t")};
    QVERIFY(run(QStringLiteral("git"), {QStringLiteral("init"), QStringLiteral("-q")}, repo));
    QVERIFY(run(QStringLiteral("git"), {QStringLiteral("add"), QStringLiteral("Cargo.toml")}, repo));
    QVERIFY(run(QStringLiteral("git"), id + QStringList{QStringLiteral("commit"), QStringLiteral("-q"), QStringLiteral("-m"), QStringLiteral("one")}, repo));
    QVERIFY(run(QStringLiteral("git"), {QStringLiteral("config"), QStringLiteral("uploadpack.allowReachableSHA1InWant"), QStringLiteral("true")}, repo));
    QProcess p;
    p.setWorkingDirectory(repo);
    p.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD")});
    QVERIFY(p.waitForFinished());
    m_commit = QString::fromLatin1(p.readAllStandardOutput()).trimmed();

    // cargo as DexNom's build runs it (tests/fake-cargo.cpp): the first run fails like a broken build does
#ifdef Q_OS_WIN
    const QString cargo = m_dir.filePath(QStringLiteral("cargo.exe"));
#else
    const QString cargo = m_dir.filePath(QStringLiteral("cargo"));
#endif
    QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CARGO), cargo));

    QJsonArray buildSteps;
    buildSteps.append(QJsonArray{cargo, QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"), QStringLiteral("victory"),
                                 QStringLiteral("--features"), QStringLiteral("diagnostics"), QStringLiteral("--bins"), QStringLiteral("--target"),
                                 QStringLiteral("x86_64-pc-windows-msvc")});
    QJsonObject feed;
    feed.insert(kId, QJsonObject{{QStringLiteral("commit"), m_commit},
                                 {QStringLiteral("repo"), QUrl::fromLocalFile(repo).toString()},
                                 {QStringLiteral("buildSteps"), buildSteps},
                                 {QStringLiteral("artifacts"), QJsonObject{{QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"), QStringLiteral("victory.exe")}}},
                                 {QStringLiteral("executable"), QStringLiteral("victory.exe")}});
    QFile f(m_dir.filePath(QStringLiteral("feed.json")));
    QVERIFY(f.open(QIODevice::WriteOnly));
    f.write(QJsonDocument(feed).toJson());
    f.close();
    qputenv("XSEMU_RUNNER_FEED", f.fileName().toUtf8());

    QVERIFY(DevFixtures::materialize(QStringLiteral(XSEMU_FIXTURES_DIR "/games"), m_dir.filePath(QStringLiteral("games"))));
    Theme::instance().install(*qApp);
}

Game TestRunnerState::game() const
{
    for (const Game& g : Library::scan({m_dir.filePath(QStringLiteral("games"))}, 3, false)) {
        if (g.title() == QLatin1String("Signal Garden"))
            return g;
    }
    return {};
}

TestRunnerState::Surfaces TestRunnerState::surfaces(Services& s, MainWindow& w)
{
    Surfaces out;
    w.showPage(Page::Runners);
    QApplication::processEvents();
    if (QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + kId))
        out.card = shown(card);

    const Game g = game();
    w.showGameDetails(g);
    QApplication::processEvents();
    out.details = shown(w.gameDetailsPage());
    w.gameDetailsPage()->runsWith()->openPicker();
    QApplication::processEvents();
    if (QWidget* pop = w.findChild<QWidget*>(QStringLiteral("runsWithPicker"))) {
        if (QWidget* row = pop->findChild<QWidget*>(QStringLiteral("runsWith-") + kId))
            out.picker = shown(row);
        pop->close();
        QApplication::processEvents();
    }

    w.showPage(Page::Warmup);
    QApplication::processEvents();
    for (QWidget* page = w.gameDetailsPage()->parentWidget(); page; page = nullptr) {
        for (QWidget* child : page->findChildren<QWidget*>(Qt::FindDirectChildrenOnly)) {
            if (QByteArray(child->metaObject()->className()) == "WarmupPage")
                out.warmup = shown(child);
        }
    }
    Q_UNUSED(s);
    return out;
}

void TestRunnerState::precacheCapabilitiesMatchInCardsAndWarmupPicker()
{
    Services s;
    s.settings.setFirstLaunchDone(true);
    s.settings.setGameFolders({m_dir.filePath(QStringLiteral("games"))});
    s.settings.setXsemuWarmup(false);
    s.library.rescanNow();
    MainWindow w(s);
    w.resize(960, 600);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));

    w.showPage(Page::Runners);
    // runners only: no XSEmu Core card on the Runners page, and no row for it in any picker
    QVERIFY(!w.findChild<QWidget*>(QStringLiteral("runner-xsemu")));
    QVERIFY(!w.findChild<QWidget*>(QStringLiteral("runner-xsemu-core")));

    w.showPage(Page::Warmup);
    auto* selector = w.findChild<RunsWithSelector*>(QStringLiteral("warmupRunner"));
    QVERIFY(selector && selector->isVisible());
    selector->openPicker();
    auto* popup = w.findChild<QWidget*>(QStringLiteral("runsWithPicker"));
    QVERIFY(popup && popup->isVisible());
    QVERIFY(!popup->findChild<QWidget*>(QStringLiteral("runsWith-xsemu")));
    QVERIFY(!popup->findChild<QWidget*>(QStringLiteral("runsWith-xsemu-core")));
    for (const auto& [id, method] : {std::pair{"kelvaroq", "Shader preload"},
                                    std::pair{"victory-nvidia", "victory.exe warm"}, std::pair{"victory-dexnom", "victory.exe warm"},
                                    std::pair{"victory-7900xtx", "Shaders + warm --used"}, std::pair{"coolfox", "Shaders + warm --used"},
                                    std::pair{"percyscarlett", ""}, std::pair{"xvalkyrie", ""}, std::pair{"openscarlett", ""}}) {
        const auto runnerId = QString::fromLatin1(id);
        auto* card = w.findChild<QWidget*>(QStringLiteral("runner-") + runnerId);
        auto* row = popup->findChild<QWidget*>(QStringLiteral("runsWith-") + runnerId);
        QVERIFY2(card && row, id);
        const auto* cardBadge = card->findChild<Badge*>(QStringLiteral("runnerPrecache"));
        const auto* rowBadge = row->findChild<Badge*>(QStringLiteral("runnerPrecache"));
        QVERIFY2(cardBadge && rowBadge, id);
        QCOMPARE(rowBadge->text(), cardBadge->text());
        const bool supported = *method != '\0';
        QCOMPARE(Runners::find(runnerId)->supportsPrecache(), supported);
        if (supported) {
            QVERIFY(rowBadge->text().startsWith(QStringLiteral("Precaching supported")));
            QVERIFY(rowBadge->text().contains(QLatin1String(method)));
        } else {
            QCOMPARE(rowBadge->text(), QStringLiteral("Precaching unsupported"));
        }
    }
}

void TestRunnerState::shareDefaultsKeepsItsActionsWhenTheBodyScrolls()
{
    const QByteArray previousGpu = qgetenv("XSEMU_GPU");
    const auto restoreGpu = qScopeGuard([&] {
        if (previousGpu.isNull())
            qunsetenv("XSEMU_GPU");
        else
            qputenv("XSEMU_GPU", previousGpu);
    });
    qputenv("XSEMU_GPU", "10de:NVIDIA Laboratory Adapter with a Deliberately Long Display Name for the Share Settings Test");
    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    QTRY_VERIFY(s.hardware.ready());
    SettingsShare::openForDefaults(&w, s);
    auto* dialog = w.findChild<Dialog*>(QStringLiteral("shareSettings"));
    QVERIFY(dialog);
    const auto* card = dialog->findChild<QWidget*>(QStringLiteral("dialogCard"));
    auto* body = dialog->findChild<QScrollArea*>(QStringLiteral("dialogBody"));
    auto* copy = dialog->findChild<QAbstractButton*>(QStringLiteral("copyShareCode"));
    const auto* code = dialog->findChild<QLabel*>(QStringLiteral("shareCode"));
    QVERIFY(card && body && copy && code);
    for (const QSize size : {QSize(1280, 720), QSize(1305, 848), QSize(1044, 678)}) {
        w.resize(size);
        QTRY_VERIFY(w.rect().marginsRemoved(QMargins(12, 12, 12, 12)).contains(card->geometry()));
        QTRY_VERIFY(body->verticalScrollBar()->maximum() > 0);
        body->verticalScrollBar()->setValue(0);
        const QRect action(copy->mapTo(dialog, QPoint()), copy->size());
        QVERIFY(card->geometry().contains(action));
        QVERIFY(action.top() > body->mapTo(dialog, QPoint(0, body->height() - 1)).y());
        body->verticalScrollBar()->setValue(body->verticalScrollBar()->maximum());
        const QRect viewport = body->viewport()->rect();
        const QRect shareCode(code->mapTo(body->viewport(), QPoint()), code->size());
        QVERIFY2(viewport.contains(shareCode), qPrintable(QStringLiteral("At %1x%2, code is %3,%4 %5x%6 in a %7x%8 viewport")
                                                             .arg(size.width()).arg(size.height()).arg(shareCode.x()).arg(shareCode.y())
                                                             .arg(shareCode.width()).arg(shareCode.height()).arg(viewport.width()).arg(viewport.height())));
        QCOMPARE(body->horizontalScrollBar()->maximum(), 0);
        QCOMPARE(QRect(copy->mapTo(dialog, QPoint()), copy->size()), action);
    }
    QTest::mouseClick(copy, Qt::LeftButton);
    QCOMPARE(QApplication::clipboard()->text(), code->property("code").toString());
}

void TestRunnerState::launchErrorKeepsItsTitleAndActions()
{
    Services s;
    s.settings.setFirstLaunchDone(true);
    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    Game missing = game();
    missing.folder = m_dir.filePath(QStringLiteral("unplugged"));
    missing.configPath = QDir(missing.folder).filePath(QStringLiteral("MicrosoftGame.config"));
    EmulatorController::LaunchCheck check;
    check.problem = EmulatorController::LaunchCheck::Problem::GameFilesMissing;
    LaunchErrors::showLaunchProblem(&w, s, missing, check, [] {});

    const auto* dialog = w.findChild<Dialog*>();
    QVERIFY(dialog && dialog->isVisible());
    const auto* card = dialog->findChild<QWidget*>(QStringLiteral("dialogCard"));
    const auto* body = dialog->findChild<QScrollArea*>(QStringLiteral("dialogBody"));
    const auto* icon = dialog->findChild<QWidget*>(QStringLiteral("dialogIcon"));
    QVERIFY(card && body && icon);
    const auto labels = card->findChildren<QLabel*>();
    const auto title = std::find_if(labels.cbegin(), labels.cend(), [&missing](const QLabel* label) {
        return label->text() == QStringLiteral("%1 can't start").arg(missing.title());
    });
    QVERIFY(title != labels.cend());
    QVERIFY(!body->isAncestorOf(*title));
    const int titleY = (*title)->mapTo(card, QPoint()).y();
    QCOMPARE(titleY - icon->mapTo(card, QPoint(0, icon->height())).y(), 16);
    QCOMPARE(body->mapTo(card, QPoint()).y() - titleY - (*title)->height(), 8);
    for (QAbstractButton* button : card->findChildren<QAbstractButton*>())
        QVERIFY(card->rect().contains(QRect(button->mapTo(card, QPoint()), button->size())));
}

void TestRunnerState::runnerPickerKeepsItsRowsAndActionsInBounds()
{
    Services s;
    s.settings.setFirstLaunchDone(true);
    s.settings.setGameFolders({m_dir.filePath(QStringLiteral("games"))});
    s.library.rescanNow();
    const Game picked = s.library.game(game().titleId());
    QVERIFY(picked.isValid());
    RunnerManager::Status missing;
    missing.state = RunnerManager::State::NotInstalled;
    s.runners.simulateForScreenshot(QStringLiteral("victory-7900xtx"), missing);
    s.runners.simulateForScreenshot(QStringLiteral("coolfox"), missing);
    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Warmup);
    auto* warmup = w.findChild<RunsWithSelector*>(QStringLiteral("warmupRunner"));
    QVERIFY(warmup);
    warmup->openPicker();
    auto* popup = w.findChild<QWidget*>(QStringLiteral("runsWithPicker"));
    QVERIFY(popup);
    const auto* card = popup->findChild<QWidget*>(QStringLiteral("runsWithCard"));
    auto* list = popup->findChild<QScrollArea*>();
    const auto rows = popup->findChildren<QWidget*>(QRegularExpression(QStringLiteral("^runsWith-")));
    const auto* core = rows.isEmpty() ? nullptr : rows.first(); // the top row
    auto* install = popup->findChild<QAbstractButton*>(QStringLiteral("runsWithInstall-coolfox"));
    const auto* manage = popup->findChild<QAbstractButton*>(QStringLiteral("manageRunners"));
    QVERIFY(card && list && core && install && manage);
    for (const QSize size : {QSize(1280, 720), QSize(1305, 848), QSize(1044, 678)}) {
        w.resize(size);
        QTRY_VERIFY(w.rect().marginsRemoved(QMargins(8, 8, 8, 8)).contains(card->geometry()));
        QTRY_VERIFY(list->verticalScrollBar()->maximum() > 0);
        list->verticalScrollBar()->setValue(0);
        QVERIFY(list->viewport()->rect().contains(QRect(core->mapTo(list->viewport(), QPoint()), core->size())));
        list->ensureWidgetVisible(install, 0, 0);
        QVERIFY(list->viewport()->rect().contains(QRect(install->mapTo(list->viewport(), QPoint()), install->size())));
        QVERIFY(card->geometry().contains(QRect(manage->mapTo(popup, QPoint()), manage->size())));
    }
    popup->close();
    auto* bottomAnchor = new RunsWithSelector(s, &w);
    bottomAnchor->setGame(picked);
    bottomAnchor->adjustSize();
    bottomAnchor->move(w.width() - bottomAnchor->width(), w.height() - bottomAnchor->height());
    bottomAnchor->show();
    bottomAnchor->openPicker();
    const auto pickers = w.findChildren<QWidget*>(QStringLiteral("runsWithPicker"));
    QVERIFY(!pickers.isEmpty());
    const auto* flipped = pickers.last()->findChild<QWidget*>(QStringLiteral("runsWithCard"));
    QVERIFY(flipped);
    QVERIFY(w.rect().marginsRemoved(QMargins(8, 8, 8, 8)).contains(flipped->geometry()));
    QVERIFY(flipped->geometry().bottom() < bottomAnchor->y());
}

void TestRunnerState::dexnomReadsInstalledEverywhere()
{
    const Game g = game();
    QVERIFY(g.isValid());
    const RunnerSpec* spec = Runners::find(kId);
    QVERIFY(spec && spec->isPinned());

    {
        Services s;
        s.settings.setFirstLaunchDone(true);
        s.settings.setGameFolders({m_dir.filePath(QStringLiteral("games"))});
        s.settings.setGameOverride(g.titleId(), QStringLiteral("runner"), kId);
        QTRY_VERIFY_WITH_TIMEOUT(s.library.game(g.titleId()).isValid(), 10000);
        MainWindow w(s);
        w.resize(1280, 800);
        w.show();
        QVERIFY(QTest::qWaitForWindowExposed(&w));
        w.showGameDetails(g);
        QVERIFY(anyContains(shown(w.gameDetailsPage()), QStringLiteral("not installed")));

        // the first build fails: Failed with the reason everywhere, never "Not installed"
        QSignalSpy done(&s.runners, &RunnerManager::installFinished);
        QString error;
        QVERIFY2(s.runners.install(kId, &error), qPrintable(error));
        QVERIFY(done.wait(60000));
        QVERIFY(!done.first().at(1).toBool());
        QCOMPARE(s.runners.status(kId).state, RunnerManager::State::Failed);
        QVERIFY2(s.runners.status(kId).error.contains(QStringLiteral("101")), qPrintable(s.runners.status(kId).error));
        Surfaces failed = surfaces(s, w);
        QVERIFY2(anyContains(failed.card, QStringLiteral("Install failed")), qPrintable(failed.card.join(QLatin1Char('|'))));
        QVERIFY2(anyContains(failed.card, QStringLiteral("could not compile")), qPrintable(failed.card.join(QLatin1Char('|'))));
        QVERIFY2(!anyContains(failed.card, QStringLiteral("Not installed")), qPrintable(failed.card.join(QLatin1Char('|'))));
        QVERIFY2(anyContains(failed.details, QStringLiteral("install failed")), qPrintable(failed.details.join(QLatin1Char('|'))));
        QVERIFY2(anyContains(failed.picker, QStringLiteral("failed")), qPrintable(failed.picker.join(QLatin1Char('|'))));
        const QString log = QDir(spec->dataDir()).filePath(QStringLiteral("install.log"));
        QVERIFY(QFileInfo::exists(log));
        QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + kId);
        QVERIFY(card->findChild<QWidget*>(QStringLiteral("installLog-") + kId)->isVisibleTo(card));
        QFile logFile(log);
        QVERIFY(logFile.open(QIODevice::ReadOnly));
        const QByteArray logText = logFile.readAll();
        QVERIFY2(logText.contains("could not compile") && logText.contains("Install failed"), logText.constData());

        // details is on screen while the second build runs and finishes, as on the user's PC
        w.showGameDetails(g);
        done.clear();
        QVERIFY2(s.runners.install(kId, &error), qPrintable(error));
        QVERIFY(done.wait(60000));
        QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
        QStringList details = shown(w.gameDetailsPage());
        QVERIFY2(!anyContains(details, QStringLiteral("not installed")), qPrintable(details.join(QLatin1Char('|'))));

        const RunnerManager::Status st = s.runners.status(kId);
        QCOMPARE(st.state, RunnerManager::State::Installed);
        QCOMPARE(st.installedVersion, m_commit.left(7));
        QCOMPARE(QDir::cleanPath(st.executable), QDir(spec->installDir()).filePath(QStringLiteral("victory.exe")));
        QVERIFY(QFileInfo::exists(st.executable));
        QVERIFY(s.runners.isRunnable(kId));
        QVERIFY(QFileInfo::exists(QDir(spec->targetDir()).filePath(QStringLiteral("x86_64-pc-windows-msvc/release/victory-warm.exe"))));
        QVERIFY(QFileInfo(QDir(spec->targetDir()).filePath(QStringLiteral("release/deps"))).isDir());
        QVERIFY(!QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("staging"))));
        QVERIFY(s.emulator.checkLaunch(g).problem != EmulatorController::LaunchCheck::Problem::RunnerNotInstalled);
        QVERIFY2(s.warmup.checkStart(g).isEmpty(), qPrintable(s.warmup.checkStart(g)));

        const Surfaces now = surfaces(s, w);
        QVERIFY2(anyContains(now.card, QStringLiteral("Installed")) && !anyContains(now.card, QStringLiteral("failed")), qPrintable(now.card.join(QLatin1Char('|'))));
        QVERIFY2(!anyContains(now.details, QStringLiteral("not installed")) && !anyContains(now.details, QStringLiteral("failed")), qPrintable(now.details.join(QLatin1Char('|'))));
        QVERIFY2(anyContains(now.picker, QStringLiteral("Installed")), qPrintable(now.picker.join(QLatin1Char('|'))));
        QVERIFY2(!anyContains(now.warmup, QStringLiteral("not installed")), qPrintable(now.warmup.join(QLatin1Char('|'))));
    }

    // a restart: the install record alone decides
    Services s;
    QTRY_VERIFY_WITH_TIMEOUT(s.library.game(g.titleId()).isValid(), 10000);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    QCOMPARE(s.runners.status(kId).state, RunnerManager::State::Installed);
    QVERIFY(s.runners.isRunnable(kId));
    const Surfaces later = surfaces(s, w);
    QVERIFY2(anyContains(later.card, QStringLiteral("Installed")) && !anyContains(later.card, QStringLiteral("failed")), qPrintable(later.card.join(QLatin1Char('|'))));
    QVERIFY2(!anyContains(later.details, QStringLiteral("not installed")), qPrintable(later.details.join(QLatin1Char('|'))));
    QVERIFY2(anyContains(later.picker, QStringLiteral("Installed")), qPrintable(later.picker.join(QLatin1Char('|'))));
    QVERIFY2(!anyContains(later.warmup, QStringLiteral("not installed")), qPrintable(later.warmup.join(QLatin1Char('|'))));
}

void TestRunnerState::changeLocationWaitsForItsRuns()
{
    const Game g = game();
    Services s;
    s.settings.setGameOverride(g.titleId(), QStringLiteral("runner"), kId);
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    const QString elsewhere = m_dir.filePath(QStringLiteral("D/runners"));

    // a game running with it
    s.emulator.simulateForScreenshot(EmulatorController::State::Running, g, {});
    QString error;
    QVERIFY(!s.runners.relocate(kId, elsewhere, RunnerManager::Relocation::Move, &error));
    QCOMPARE(error, QStringLiteral("DexNom fork is running Signal Garden; stop the game first."));
    // the card's dialog says why and keeps Move disabled
    w.showPage(Page::Runners);
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + kId);
    auto* change = card->findChild<QAbstractButton*>(QStringLiteral("location-") + kId);
    QVERIFY(change && change->isVisible());
    QTest::mouseClick(change, Qt::LeftButton);
    QWidget* dialog = w.findChild<QWidget*>(QStringLiteral("changeLocation"));
    QVERIFY(dialog);
    QVERIFY(anyContains(shown(dialog), QStringLiteral("stop the game first")));
    QVERIFY(!dialog->findChild<QAbstractButton*>(QStringLiteral("locationConfirm"))->isEnabled());
    QMetaObject::invokeMethod(dialog, "dismiss");
    // and Uninstall waits too: refused, and the card's button is off with the reason
    QVERIFY(!s.runners.uninstall(kId, &error));
    QCOMPARE(error, QStringLiteral("DexNom fork is running Signal Garden; stop the game first."));
    QCOMPARE(s.runners.status(kId).state, RunnerManager::State::Installed);
    auto* uninstall = card->findChild<QAbstractButton*>(QStringLiteral("uninstall-") + kId);
    QVERIFY(uninstall && uninstall->isVisible());
    QVERIFY(!uninstall->isEnabled());
    QCOMPARE(uninstall->toolTip(), error);
    s.emulator.simulateForScreenshot(EmulatorController::State::Idle, g, {});
    QVERIFY(uninstall->isEnabled());

    // its pre-cache running
    WarmupController::Progress p;
    p.runnerId = kId;
    s.warmup.simulateForScreenshot(WarmupController::State::Running, g, p);
    QVERIFY(!s.runners.relocate(kId, elsewhere, RunnerManager::Relocation::Move, &error));
    QCOMPARE(error, QStringLiteral("DexNom fork is pre-caching Signal Garden; cancel the pre-cache first."));
    QVERIFY(!s.runners.uninstall(kId, &error));
    QCOMPARE(error, QStringLiteral("DexNom fork is pre-caching Signal Garden; cancel the pre-cache first."));
    QVERIFY(!uninstall->isEnabled());
    s.warmup.simulateForScreenshot(WarmupController::State::Idle, g, {});

    // free again: Move from the dialog, and every surface reads Installed at the new place
    QVERIFY(s.runners.busyReason(kId).isEmpty());
    QSignalSpy moved(&s.runners, &RunnerManager::relocated);
    RunnerUi::changeLocation(&w, s, kId, elsewhere);
    dialog = w.findChildren<QWidget*>(QStringLiteral("changeLocation")).last();
    QVERIFY(dialog->findChild<QWidget*>(QStringLiteral("locationMove"))->isVisibleTo(dialog));
    auto* confirm = dialog->findChild<QAbstractButton*>(QStringLiteral("locationConfirm"));
    QVERIFY(confirm->isEnabled());
    QTest::mouseClick(confirm, Qt::LeftButton);
    QVERIFY(moved.count() == 1 || moved.wait(30000));
    QVERIFY2(moved.first().at(1).toBool(), qPrintable(moved.first().at(2).toString()));
    QCOMPARE(s.runners.status(kId).state, RunnerManager::State::Installed);
    QCOMPARE(s.runners.status(kId).executable, QDir(elsewhere).filePath(kId + QStringLiteral("/bin/victory.exe")));
    const Surfaces after = surfaces(s, w);
    QVERIFY2(anyContains(after.card, QStringLiteral("Installed")), qPrintable(after.card.join(QLatin1Char('|'))));
    QVERIFY2(!anyContains(after.details, QStringLiteral("not installed")), qPrintable(after.details.join(QLatin1Char('|'))));
    QVERIFY(s.emulator.checkLaunch(g).problem != EmulatorController::LaunchCheck::Problem::RunnerNotInstalled);
    QVERIFY(s.warmup.checkStart(g).isEmpty());

    // an open picker follows a location change (every runner's state at once) as one picker
    w.showGameDetails(g);
    w.gameDetailsPage()->runsWith()->openPicker();
    s.settings.setRunnerLocation(QStringLiteral("kelvaroq"), m_dir.filePath(QStringLiteral("K")));
    QTest::qWait(50);
    int open = 0;
    for (QWidget* pop : w.findChildren<QWidget*>(QStringLiteral("runsWithPicker")))
        open += pop->isVisible() ? 1 : 0;
    QCOMPARE(open, 1);
    s.settings.setRunnerLocation(QStringLiteral("kelvaroq"), {});
}

void TestRunnerState::leftOverFilesOfferReinstallAndUninstall()
{
    // an uninstall that could not delete everything keeps runner.json; its program is gone
    const RunnerSpec* spec = Runners::find(kId);
    {
        Services before;
        QCOMPARE(before.runners.status(kId).state, RunnerManager::State::Installed);
        QVERIFY(QFile::remove(before.runners.status(kId).executable));
    }
    QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json"))));

    Services s;
    const RunnerManager::Status st = s.runners.status(kId);
    QCOMPARE(st.state, RunnerManager::State::Failed);
    QCOMPARE(st.error, QStringLiteral("Some files of DexNom fork were left in %1. Install it again over them, or uninstall to delete them.")
                           .arg(QDir::toNativeSeparators(spec->dataDir())));
    QVERIFY(!s.runners.isRunnable(kId));
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-") + kId);
    QVERIFY(card);
    auto* install = card->findChild<QAbstractButton*>(QStringLiteral("install-") + kId);
    auto* uninstall = card->findChild<QAbstractButton*>(QStringLiteral("uninstall-") + kId);
    QVERIFY(install && install->isVisibleTo(card) && install->isEnabled());
    QCOMPARE(install->text(), QStringLiteral("Reinstall"));
    QVERIFY(uninstall && uninstall->isVisibleTo(card) && uninstall->isEnabled());
    QVERIFY2(anyContains(shown(card), QStringLiteral("were left in")), qPrintable(shown(card).join(QLatin1Char('|'))));

    // Reinstall builds over the left-over files
    QSignalSpy done(&s.runners, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(s.runners.install(kId, &error), qPrintable(error));
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    QCOMPARE(s.runners.status(kId).state, RunnerManager::State::Installed);
    QVERIFY(s.runners.isRunnable(kId));
    QApplication::processEvents();
    QVERIFY(!install->isVisibleTo(card));
}

void TestRunnerState::coolfoxAmbientSwitchIsOnByDefault()
{
    Services s;
    MainWindow w(s);
    w.resize(1280, 800);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Runners);
    QApplication::processEvents();
    QWidget* card = w.findChild<QWidget*>(QStringLiteral("runner-coolfox"));
    QVERIFY(card);
    QVERIFY(anyContains(shown(card), QStringLiteral("Author's ambient light")));
    QVERIFY(anyContains(shown(card), QStringLiteral("doesn't check the console licence")));
    QVERIFY(anyContains(shown(card), QStringLiteral("always runs the game as a Series S")));
    auto* toggle = card->findChild<QAbstractButton*>(QStringLiteral("option-coolfox-ambient"));
    QVERIFY(toggle && toggle->isVisibleTo(card));
    QVERIFY(toggle->isChecked()); // its Play-VIctory.cmd sets the light on every run
    QVERIFY(s.settings.runnerOptions(QStringLiteral("coolfox")).value(QStringLiteral("ambient"), true));
    QTest::mouseClick(toggle, Qt::LeftButton);
    QVERIFY(!toggle->isChecked());
    QVERIFY(!s.settings.runnerOptions(QStringLiteral("coolfox")).value(QStringLiteral("ambient"), true));
    QTest::mouseClick(toggle, Qt::LeftButton);
    QVERIFY(toggle->isChecked());
    QVERIFY(s.settings.runnerOptions(QStringLiteral("coolfox")).value(QStringLiteral("ambient"), false));
}

void TestRunnerState::the7900xtxPinIsFetchedFromSourcesThatExist()
{
    // The fork's own GitHub repository (and its author's account) is gone, and upstream VIctory is under
    // a DMCA block; the curated entry must therefore name the audited commit, its tree, and more than
    // one source off GitHub to fetch it from, its own copy on its forge first. The feed above re-pins
    // VIctory (DexNom) only, so this reads the curated list as it ships.
    const RunnerSpec* r = Runners::find(QStringLiteral("victory-7900xtx"));
    QVERIFY(r);
    QCOMPARE(r->install, RunnerSpec::Install::BuildFromSource);
    QCOMPARE(r->commit.size(), 40);
    QCOMPARE(r->tree.size(), 40);
    QVERIFY(r->remotes.size() >= 2);
    QCOMPARE(r->fetchUrls().first(), r->cloneUrl());
    QCOMPARE(RunnerUi::owner(*r), QStringLiteral("by avatarmanz")); // not the copy's "github/" folder
    for (const QString& url : r->fetchUrls()) {
        QVERIFY2(url.startsWith(QLatin1String("https://")) && url.endsWith(QLatin1String(".git")), qPrintable(url));
        QVERIFY2(!url.startsWith(QLatin1String("https://github.com/")), qPrintable(url)); // every GitHub source is gone
    }
    // the build it pins is the fork's own: the diag profile and the diagnostics feature
    QCOMPARE(r->buildSteps.size(), 1);
    QVERIFY(r->buildSteps.first().contains(QStringLiteral("diag")));
    QVERIFY(r->buildSteps.first().contains(QStringLiteral("diagnostics")));
    QCOMPARE(r->artifacts, (QList<QPair<QString, QString>>{{QStringLiteral("diag/victory.exe"), QStringLiteral("victory.exe")}}));

    // and the other source builds name their audited tree too
    for (const QString& id : {QStringLiteral("victory-dexnom"), QStringLiteral("coolfox")}) {
        const RunnerSpec* s = Runners::find(id);
        QVERIFY(s);
        if (s->commit != m_commit) // the feed re-pins VIctory (DexNom) here
            QCOMPARE(s->tree.size(), 40);
    }
}

// The daily pin bump moves a runner's pin past the copy a person has installed; a pre-cache runs that
// installed copy, so the Warm-up page names its version, before and during the pass.
void TestRunnerState::warmupNamesTheInstalledCopyNotThePin()
{
    const QString id = QStringLiteral("kelvaroq");
    const QString installedVersion = QStringLiteral("v0.1.9");
    const QString pin = Runners::find(id)->pinnedVersion();
    QVERIFY(!pin.isEmpty() && pin != installedVersion);

    Services s;
    s.settings.setFirstLaunchDone(true);
    s.settings.setGameFolders({m_dir.filePath(QStringLiteral("games"))});
    s.library.rescanNow();
    const Game picked = s.library.game(game().titleId());
    QVERIFY(picked.isValid());
    const QString exe = m_dir.filePath(QStringLiteral("kelvaroq-older/Kelvaroq.exe"));
    QVERIFY(QDir().mkpath(QFileInfo(exe).absolutePath()));
    QFile program(exe);
    QVERIFY(program.open(QIODevice::WriteOnly));
    program.write("MZ");
    program.close();
    RunnerManager::Status older;
    older.state = RunnerManager::State::UpdateAvailable;
    older.installedVersion = installedVersion;
    older.pinnedVersion = pin;
    older.updateVersion = pin;
    older.executable = exe;
    s.runners.simulateForScreenshot(id, older);
    s.settings.setGameOverride(picked.titleId(), QStringLiteral("runner"), id);
    QCOMPARE(s.warmup.runnerFor(picked)->id, id);

    MainWindow w(s);
    w.resize(1280, 720);
    w.show();
    QVERIFY(QTest::qWaitForWindowExposed(&w));
    w.showPage(Page::Warmup);
    QWidget* page = nullptr;
    for (QWidget* child : w.gameDetailsPage()->parentWidget()->findChildren<QWidget*>(Qt::FindDirectChildrenOnly)) {
        if (QByteArray(child->metaObject()->className()) == "WarmupPage")
            page = child;
    }
    QVERIFY(page);
    QComboBox* games = nullptr;
    for (QComboBox* box : page->findChildren<QComboBox*>()) {
        if (box->findData(picked.titleId()) >= 0)
            games = box;
    }
    QVERIFY(games);
    // as a person picks it: the page follows activated, not a programmatic index change
    const auto pick = [games, &picked] {
        games->setCurrentIndex(games->findData(picked.titleId()));
        emit games->activated(games->currentIndex());
    };
    pick();

    const QString named = QStringLiteral("Kelvaroq ") + installedVersion;
    QTRY_VERIFY2(shown(page).contains(named), qPrintable(shown(page).join(QStringLiteral(" | "))));
    QVERIFY2(!anyContains(shown(page), pin), qPrintable(shown(page).join(QStringLiteral(" | "))));

    WarmupController::Progress running;
    running.runnerId = id;
    running.phase = QStringLiteral("Building pipelines");
    running.step = 2;
    running.stepCount = 2;
    running.done = 120;
    running.total = 812;
    s.warmup.simulateForScreenshot(WarmupController::State::Running, picked, running);
    QTRY_VERIFY(shown(page).contains(QStringLiteral("Pre-caching shaders with Kelvaroq")));
    QVERIFY2(anyContains(shown(page), named + QStringLiteral(" \u00B7 Building pipelines")), qPrintable(shown(page).join(QStringLiteral(" | "))));
    QVERIFY(!anyContains(shown(page), pin));
    s.warmup.simulateForScreenshot(WarmupController::State::Cancelled, picked, running);

    // a runner with no pre-cache says so on the page instead of naming a pass it cannot run
    const QString larp = QStringLiteral("larp");
    QVERIFY(!Runners::find(larp)->supportsPrecache());
    RunnerManager::Status installed;
    installed.state = RunnerManager::State::Installed;
    installed.installedVersion = Runners::find(larp)->pinnedVersion();
    installed.pinnedVersion = installed.installedVersion;
    installed.executable = exe;
    s.runners.simulateForScreenshot(larp, installed);
    s.settings.setGameOverride(picked.titleId(), QStringLiteral("runner"), larp);
    pick();
    QTRY_VERIFY2(shown(page).contains(Runners::find(larp)->precacheUnsupportedReason()), qPrintable(shown(page).join(QStringLiteral(" | "))));
}

QTEST_MAIN(TestRunnerState)
#include "tst_runnerstate.moc"
