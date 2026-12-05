// EmulatorController and WarmupController against fake-xsemu: real processes, real pipe, real JSON.
#include "AppSettings.h"
#include "CustomRunner.h"
#include "DevFixtures.h"
#include "EmulatorBuild.h"
#include "EmulatorController.h"
#include "LaunchConfig.h"
#include "Library.h"
#include "Paths.h"
#include "ProcessGate.h"
#include "Runner.h"
#include "RunnerManager.h"
#include "TitleConfig.h"
#include "WarmupController.h"

#include <QDebug>
#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QProcess>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QStandardPaths>
#include <QTemporaryDir>
#include <QTest>

#include <algorithm>
#include <atomic>
#include <chrono>
#include <future>

class TestControllers : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void init();
    void cleanup();
    void warmupFinishesThroughEveryPhase();
    void warmupCancel();
    void warmupFailure();
    void warmupFailureKeepsWhatItBuilt();
    void warmupContinueBuildsOnlyWhatIsLeft();
    void warmupFinishedWithLeftoversIsNotAFailure();
    void warmupResumeSurvivesTheLauncherClosing();
    void warmupRefused();
    void runnerPrecacheRunsEachStep();
    void runnerPrecacheCancelClosesStdin();
    void victoryConfigWrittenForPrecacheAndLaunch();
    void customRunnerPrecaches();
    void dexnomRunsAsSeriesXOnly();
    void xtxWarmWaitsForThePipelineBook();
    void kelvaroqNothingToBuildYet();
    void silentPrecacheIsNotFinished();
    void coolfoxRunsWithItsOwnEnvironment();
    void eachRunnerTakesItsOwnGameSettings();
    void xtxSettingsReachItsRuns();
    void dexnomSettingsReachItsRuns();
    void runnersGitHubLostComeFromTheirCopies();
    void coolfoxSettingsReachItsRuns();
    void liteSettingsReachItsRuns();
    void foxhoundSettingsReachItsRuns();
    void kelvaroqOptionsReachItsRuns();
    void gameRunPauseResumeStop();
    void coreSettingsAreKeptPerGame();
    void consoleChoiceAndF3AgreeOnTheCoresConsole();
    void aConsoleTheCoreDidNotTakeIsLogged();
    void playAndWarmupShareTheRunEnvironment();
    void gameCrash();
    void gameFilesMissing();
    void oneProcessAtATime();
    void emulatorTooOldIsNeverStarted();
    void aRunnerWithoutPrecacheSaysSo();
    void warmupRefusesWithoutTheRuntime();
    void launchRefusalForTheMissingRuntimeReadsOnce();
    void aBrokenVersionMustUpdateAndANewVersionEmptiesItsCaches();
    void nvidiaRunnerPrecachesRecordedPipelines();
    void busyMarkerBlocksPlayAndWarmup();
    void runningEmulatorProcessBlocks();
    void probeChildIsNotAnotherEmulator();

private:
    // A setting: a value it offers, its variable, and what a run gets without a choice (null: not set).
    struct SettingCase {
        QString key;
        QString value;
        QString variable;
        QString atDefault;
    };
    // An option: its default, and the variables a run gets with it on and with it off (null: not set).
    struct OptionCase {
        QString key;
        bool on;
        QList<QPair<QString, QString>> whenOn;
        QList<QPair<QString, QString>> whenOff;
    };
    // Every setting and option the runner declares is listed, and each reaches a run as its variable
    // only, at its default and at a chosen value, with the run's arguments its launch line.
    void checkRunsGet(const QString& id, const QString& deviceType, const QList<SettingCase>& settings, const QList<OptionCase>& options);
    Game fixtureGame(const QString& title) const;
    void installFakeKelvaroq() const { installFakeRunner(QStringLiteral("kelvaroq")); }
    void installFakeRunner(const QString& id, const QString& version = {}) const;
    WarmupRun precache(const QString& id, const Game& game, QStringList* steps = nullptr);
    QTemporaryDir m_fixtures;
    std::unique_ptr<QTemporaryDir> m_dir;
    std::unique_ptr<AppSettings> m_settings;
    std::unique_ptr<ProcessGate> m_gate;
    GameList m_games;
};

void TestControllers::initTestCase()
{
    qputenv("XSEMU_EMULATOR", XSEMU_FAKE_EMULATOR_PATH);
    qputenv("FAKE_XSEMU_TICK_MS", "5");
    // Kelvaroq at its curated pin on any OS, played by a copy of fake-xsemu (read before the list is first used)
    qputenv("XSEMU_RUNNERS_DIR", m_fixtures.filePath(QStringLiteral("runners")).toUtf8());
    QFile feed(m_fixtures.filePath(QStringLiteral("feed.json")));
    QVERIFY(feed.open(QIODevice::WriteOnly));
    feed.write(R"({"kelvaroq": {"keep": true}, "victory-dexnom": {"keep": true}, "victory-7900xtx": {"keep": true}, "coolfox": {"keep": true}, )"
               R"("percyscarlett": {"keep": true}, "victory-nvidia": {"keep": true}, "larp": {"keep": true}})");
    feed.close();
    qputenv("XSEMU_RUNNER_FEED", feed.fileName().toUtf8());
    QVERIFY(DevFixtures::materialize(QStringLiteral(XSEMU_FIXTURES_DIR "/games"), m_fixtures.filePath(QStringLiteral("games"))));
    m_games = Library::scan({m_fixtures.filePath(QStringLiteral("games"))}, 3, false);
    QCOMPARE(m_games.size(), 4);
}

void TestControllers::init()
{
    m_dir = std::make_unique<QTemporaryDir>();
    qputenv("XCL_DATA_ROOT", m_dir->filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("FAKE_XSEMU_SCENARIO", "ok");
    m_settings = std::make_unique<AppSettings>(m_dir->filePath(QStringLiteral("settings.ini")));
    m_settings->setLaunchNeedMb(0);
    m_settings->setXsemuWarmup(true);
    // these tests drive the protocol Core (fake-xsemu through XSEMU_EMULATOR): it is no default any
    // more, so every game asks for it here unless a test picks a runner
    m_settings->setDefaultRunner(QString::fromLatin1(Runners::kProtocolCore));
    m_gate = std::make_unique<ProcessGate>();
}

void TestControllers::cleanup()
{
    m_gate.reset();
    m_settings.reset();
    m_dir.reset();
}

Game TestControllers::fixtureGame(const QString& title) const
{
    for (const Game& g : m_games) {
        if (g.title() == title)
            return g;
    }
    return {};
}

void TestControllers::installFakeRunner(const QString& id, const QString& version) const
{
    const RunnerSpec* spec = Runners::find(id);
    QVERIFY(spec);
    const QString exe = QDir(spec->installDir()).filePath(spec->executable);
    QDir().mkpath(QFileInfo(exe).absolutePath());
    QFile::remove(exe);
    QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH), exe));
    QFile rec(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(rec.open(QIODevice::WriteOnly | QIODevice::Truncate));
    rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id}, {QStringLiteral("version"), version.isEmpty() ? spec->pinnedVersion() : version},
                                        {QStringLiteral("executable"), spec->executable}})
                  .toJson());
}

void TestControllers::runnerPrecacheRunsEachStep()
{
    installFakeKelvaroq();
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), QStringLiteral("kelvaroq"));
    RunnerManager runners;
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QCOMPARE(w.runnerFor(game)->id, QStringLiteral("kelvaroq"));
    QVERIFY2(w.checkStart(game).isEmpty(), qPrintable(w.checkStart(game)));
    QStringList steps;
    connect(&w, &WarmupController::progressChanged, this, [&] {
        if (steps.isEmpty() || steps.last() != w.progress().phase)
            steps << w.progress().phase;
    });
    QSignalSpy finished(&w, &WarmupController::finished);
    QString error;
    QVERIFY2(w.start(false, game, &error), qPrintable(error));
    QCOMPARE(m_gate->owner(), ProcessGate::Owner::Warmup);
    QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
    QCOMPARE(w.state(), WarmupController::State::Finished);
    QCOMPARE(steps, (QStringList{QStringLiteral("Checking what to build"), QStringLiteral("Building pipelines")}));
    const WarmupRun run = *w.lastRun();
    QCOMPARE(run.runnerId, QStringLiteral("kelvaroq"));
    QCOMPARE(run.done, 812);
    QCOMPARE(run.total, 812);
    QCOMPARE(run.exitCode, 0);
    QVERIFY(m_gate->isFree());
    QCOMPARE(m_settings->recentWarmups().first().runnerId, QStringLiteral("kelvaroq"));
}

void TestControllers::runnerPrecacheCancelClosesStdin()
{
    qputenv("FAKE_XSEMU_TICK_MS", "40");
    installFakeKelvaroq();
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), QStringLiteral("kelvaroq"));
    RunnerManager runners;
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(false, game));
    QTRY_VERIFY_WITH_TIMEOUT(w.progress().step == 2 && w.progress().done > 0, 10000);
    w.cancel();
    QVERIFY(finished.wait(10000));
    QCOMPARE(w.state(), WarmupController::State::Cancelled);
    QCOMPARE(w.lastRun()->exitCode, 0); // closing stdin let it stop on its own; nothing was killed
    QVERIFY(w.lastRun()->done < 812);
    qputenv("FAKE_XSEMU_TICK_MS", "5");
}

WarmupRun TestControllers::precache(const QString& id, const Game& game, QStringList* steps)
{
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    connect(&w, &WarmupController::progressChanged, this, [&] {
        if (steps && (steps->isEmpty() || steps->last() != w.progress().phase))
            *steps << w.progress().phase;
    });
    QSignalSpy finished(&w, &WarmupController::finished);
    QString error;
    if (!w.start(false, game, &error)) {
        qWarning() << error;
        return {};
    }
    if (!finished.wait(20000))
        qWarning() << "no result" << w.stderrTail();
    if (w.state() != WarmupController::State::Finished && w.state() != WarmupController::State::Failed)
        qWarning() << "state" << int(w.state());
    return w.lastRun().value_or(WarmupRun{});
}

static QString tomlString(const QString& path)
{
    QString s = QDir::toNativeSeparators(QDir::cleanPath(path));
    s.replace(QLatin1Char('\\'), QLatin1String("\\\\"));
    return QLatin1Char('"') + s + QLatin1Char('"');
}

static QString readText(const QString& path)
{
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? QString::fromUtf8(f.readAll()) : QString();
}

void TestControllers::victoryConfigWrittenForPrecacheAndLaunch()
{
    const QString id = QStringLiteral("victory-dexnom");
    installFakeRunner(id);
    const RunnerSpec* spec = Runners::find(id);
    const QString exe = QDir(spec->installDir()).filePath(spec->executable);
    const QString toml = QDir(spec->dataDir()).filePath(QStringLiteral("data/victory.toml"));
    QFile::remove(toml);

    // the stand-in stops as the fork does when VICTORY_CONFIG names a missing file
    QProcess bare;
    QProcessEnvironment env = QProcessEnvironment::systemEnvironment();
    env.insert(QStringLiteral("VICTORY_CONFIG"), toml);
    bare.setProcessEnvironment(env);
    bare.start(exe, {QStringLiteral("warm"), QStringLiteral("--no-rt"), QStringLiteral("--jobs"), QStringLiteral("2"), m_fixtures.path()});
    QVERIFY(bare.waitForFinished(10000));
    QCOMPARE(bare.exitCode(), 1);
    QVERIFY2(bare.readAllStandardError().contains("which does not exist"), "no config error");

    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    QStringList steps;
    const WarmupRun run = precache(id, game, &steps);
    QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
    QCOMPARE(run.exitCode, 0);
    QCOMPARE(run.done, 4210);
    QCOMPARE(run.total, 4210);
    QCOMPARE(steps, QStringList{QStringLiteral("Translating shaders")});
    const auto expected = [&](const QString& runnerDir) {
        return QStringLiteral("[paths]\ngame_dir = %1\ncache_dir = %2\ndata_dir = %3\n")
            .arg(tomlString(game.folder), tomlString(runnerDir + QStringLiteral("/cache")), tomlString(runnerDir + QStringLiteral("/data")));
    };
    QVERIFY2(readText(toml).endsWith(expected(spec->dataDir())), qPrintable(readText(toml)));
    QVERIFY(QFileInfo(QDir(spec->dataDir()).filePath(QStringLiteral("cache"))).isDir());

    // a launch writes it too, and the stand-in keeps running with it
    QFile::remove(toml);
    {
        RunnerManager runners;
        EmulatorController emu(*m_settings, *m_gate);
        emu.setRunners(&runners);
        QSignalSpy exited(&emu, &EmulatorController::exited);
        QString error;
        QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
        QVERIFY(QFileInfo::exists(toml));
        QVERIFY(!exited.wait(1500));
        QVERIFY(emu.isActive());
        emu.stop();
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Idle, 15000);
    }

    // moved elsewhere: the next run's file names the new folders
    const QString elsewhere = m_dir->filePath(QStringLiteral("D/runners"));
    {
        RunnerManager runners;
        runners.setSettings(m_settings.get());
        QSignalSpy moved(&runners, &RunnerManager::relocated);
        QString error;
        QVERIFY2(runners.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error), qPrintable(error));
        QVERIFY(moved.count() == 1 || moved.wait(30000));
        QVERIFY2(moved.first().at(1).toBool(), qPrintable(moved.first().at(2).toString()));
    }
    const QString movedDir = QDir(elsewhere).filePath(id);
    QCOMPARE(QDir::cleanPath(spec->dataDir()), QDir::cleanPath(movedDir));
    QVERIFY(precache(id, game).result == WarmupRun::Result::Finished);
    const QString movedToml = QDir(movedDir).filePath(QStringLiteral("data/victory.toml"));
    QVERIFY2(readText(movedToml).endsWith(expected(movedDir)), qPrintable(readText(movedToml)));
    RunnerManager back;
    back.setSettings(m_settings.get());
    QSignalSpy home(&back, &RunnerManager::relocated);
    QVERIFY(back.relocate(id, Paths::runnersDir(), RunnerManager::Relocation::Move));
    QVERIFY(home.count() == 1 || home.wait(30000));
    QVERIFY(home.first().at(1).toBool());
}

void TestControllers::xtxWarmWaitsForThePipelineBook()
{
    const QString id = QStringLiteral("victory-7900xtx");
    installFakeRunner(id);
    const RunnerSpec* spec = Runners::find(id);
    QDir pipelines(QDir(spec->dataDir()).filePath(QStringLiteral("cache/pipelines")));
    pipelines.removeRecursively();
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const QString note = QStringLiteral("Play once with the 7900 XTX fork to record pipelines; the next warm-up builds them.");

    // no book yet: shaders only, with the note
    QStringList steps;
    WarmupRun run = precache(id, game, &steps);
    QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
    QCOMPARE(steps, QStringList{QStringLiteral("Translating shaders")});
    QCOMPARE(run.done, 4210);
    QCOMPARE(run.message, note);
    QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("data/victory.toml"))));

    // a book, but an empty early list: still skipped
    QVERIFY(QDir().mkpath(pipelines.path()));
    const auto write = [&](const QString& name, const QByteArray& bytes) {
        QFile f(pipelines.filePath(name));
        QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate));
        f.write(bytes);
    };
    write(QStringLiteral("known-pipelines.bin"), QByteArray(2000, '\n'));
    write(QStringLiteral("early-pipelines.txt"), {});
    steps.clear();
    run = precache(id, game, &steps);
    QCOMPARE(steps, QStringList{QStringLiteral("Translating shaders")});
    QCOMPARE(run.message, note);

    // both: the pipelines are built
    write(QStringLiteral("early-pipelines.txt"), "0011223344556677\n");
    steps.clear();
    run = precache(id, game, &steps);
    QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
    QCOMPARE(steps, (QStringList{QStringLiteral("Translating shaders"), QStringLiteral("Building pipelines")}));
    QCOMPARE(run.total, 1996);
    QVERIFY(run.message.isEmpty());
    QVERIFY(spec->environment.contains(qMakePair(QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1"))));
    QVERIFY(!Runners::find(QStringLiteral("victory-dexnom"))->environment.contains(qMakePair(QStringLiteral("VICTORY_PIPELINE_BOOK"), QStringLiteral("1"))));
}

void TestControllers::kelvaroqNothingToBuildYet()
{
    installFakeKelvaroq();
    qputenv("FAKE_XSEMU_WAITING", "0");
    QStringList steps;
    const WarmupRun run = precache(QStringLiteral("kelvaroq"), fixtureGame(QStringLiteral("Signal Garden")), &steps);
    qunsetenv("FAKE_XSEMU_WAITING");
    QCOMPARE(run.result, WarmupRun::Result::NothingToBuild);
    QCOMPARE(run.exitCode, 0);
    QCOMPARE(run.message, QStringLiteral("Play once with Kelvaroq, then warm up."));
    QCOMPARE(steps, QStringList{QStringLiteral("Checking what to build")});
    QCOMPARE(m_settings->recentWarmups().first().result, WarmupRun::Result::NothingToBuild);
    QCOMPARE(m_settings->recentWarmups().first().message, run.message);
}

void TestControllers::silentPrecacheIsNotFinished()
{
    installFakeRunner(QStringLiteral("victory-dexnom"));
    qputenv("FAKE_XSEMU_SCENARIO", "silent");
    const WarmupRun run = precache(QStringLiteral("victory-dexnom"), fixtureGame(QStringLiteral("Signal Garden")));
    QCOMPARE(run.result, WarmupRun::Result::NothingToBuild);
    QCOMPARE(run.exitCode, 0);
    QVERIFY2(run.message.contains(QStringLiteral("finished without building anything")), qPrintable(run.message));
}

// what fake-xsemu recorded about its last invocation (FAKE_XSEMU_RECORD)
static QJsonObject lastRecord(const QString& path)
{
    const QStringList lines = readText(path).split(QLatin1Char('\n'), Qt::SkipEmptyParts);
    return lines.isEmpty() ? QJsonObject() : QJsonDocument::fromJson(lines.last().toUtf8()).object();
}

// VIctory (DexNom) has no Series S mode: even a saved Series S starts it as Series X, and the
// override is written to the title's launcher log rather than passing silently.
void TestControllers::dexnomRunsAsSeriesXOnly()
{
    const QString id = QStringLiteral("victory-dexnom");
    installFakeRunner(id);
    const QString record = m_dir->filePath(QStringLiteral("record.jsonl"));
    qputenv("FAKE_XSEMU_RECORD", record.toUtf8());
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    m_settings->setGameOverride(game.titleId(), QStringLiteral("device_type"), QStringLiteral("lockhart"));
    QCOMPARE(LaunchConfig::chosenDeviceType(*m_settings, game.titleId()), QStringLiteral("lockhart"));
    QCOMPARE(LaunchConfig::deviceType(*m_settings, game.titleId()), QStringLiteral("anaconda"));

    RunnerManager runners;
    EmulatorController emu(*m_settings, *m_gate);
    emu.setRunners(&runners);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QSignalSpy logged(&emu, &EmulatorController::logLine);
    QString error;
    QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
    // the fake records once its process is up, a moment after startTree returns
    QTRY_VERIFY_WITH_TIMEOUT(QFileInfo::exists(record), 5000);
    const QJsonArray args = lastRecord(record).value(QStringLiteral("args")).toArray();
    int flag = -1;
    for (int i = 0; i + 1 < args.size(); ++i) {
        if (args.at(i).toString() == QLatin1String("--console"))
            flag = i;
    }
    QVERIFY(flag >= 0);
    QCOMPARE(args.at(flag + 1).toString(), QStringLiteral("series-x"));
    QVERIFY(!exited.wait(1500));
    QVERIFY(emu.isActive());
    bool announced = false;
    for (const QList<QVariant>& line : logged) {
        if (line.value(0).toString().contains(QStringLiteral("Series X only")))
            announced = true;
    }
    QVERIFY2(announced, "the launch says the console was overridden");
    const QString launcherLog = QDir(Paths::logsDir(game.titleId())).filePath(QStringLiteral("launcher.log"));
    QVERIFY2(readText(launcherLog).contains(QStringLiteral("instead of Series S")), qPrintable(readText(launcherLog)));
    emu.stop();
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Idle, 15000);
    qunsetenv("FAKE_XSEMU_RECORD");
}

// A custom runner pre-caches with the command its own fork defines; the import reads that from the
// fork's source at the pinned commit, and the Warm-up run must reach the runner's binary with it.
void TestControllers::customRunnerPrecaches()
{
    const QJsonObject source{{QStringLiteral("commit"), QStringLiteral("64bd58f5fb794216894bc0e33e03a3a64d19c347")},
                             {QStringLiteral("tree"), QStringLiteral("34844940e7b4325f8c7cc5a202b29460d29cfa74")},
                             {QStringLiteral("needsTables"), false},
                             {QStringLiteral("precache"), QStringLiteral("warm")}};
    const auto spec = CustomRunner::victory(QStringLiteral("fixture/victory"), source);
    QVERIFY(spec);
    QVERIFY(spec->supportsPrecache());
    QCOMPARE(spec->precache.size(), 1);
    m_settings->setCustomRunner(spec->repo, source.toVariantMap());
    const QString exe = QDir(spec->installDir()).filePath(spec->executable);
    QDir().mkpath(QFileInfo(exe).absolutePath());
    QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH), exe));
    QFile record(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(record.open(QIODevice::WriteOnly | QIODevice::Truncate));
    record.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id},
                                           {QStringLiteral("version"), spec->pinnedVersion()},
                                           {QStringLiteral("executable"), spec->executable}}).toJson());
    record.close();
    const QString recordFile = m_dir->filePath(QStringLiteral("custom-record.jsonl"));
    qputenv("FAKE_XSEMU_RECORD", recordFile.toUtf8());

    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), spec->id);
    RunnerManager runners;
    runners.setSettings(m_settings.get());
    QCOMPARE(runners.status(spec->id).state, RunnerManager::State::Installed);
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY2(w.start(false, game), qPrintable(w.checkStart(game)));
    QVERIFY(finished.wait(20000));
    QTRY_VERIFY_WITH_TIMEOUT(QFileInfo::exists(recordFile), 5000);
    const QJsonArray args = lastRecord(recordFile).value(QStringLiteral("args")).toArray();
    QCOMPARE(args.at(0).toString(), QStringLiteral("warm"));
    QCOMPARE(args.at(1).toString(), QStringLiteral("--jobs"));
    QCOMPARE(QDir::cleanPath(QDir::fromNativeSeparators(args.at(3).toString())), QDir::cleanPath(game.folder));
    qunsetenv("FAKE_XSEMU_RECORD");
}

void TestControllers::coolfoxRunsWithItsOwnEnvironment()
{
    const QString id = QStringLiteral("coolfox");
    installFakeRunner(id);
    const RunnerSpec* spec = Runners::find(id);
    const QString record = m_dir->filePath(QStringLiteral("record.jsonl"));
    qputenv("FAKE_XSEMU_RECORD", record.toUtf8());
    // never passed on, even when the launcher's own environment has them
    qputenv("VICTORY_KEYS", "2:F1");
    qputenv("VICTORY_CONFIG", m_dir->filePath(QStringLiteral("missing.toml")).toUtf8());
    const auto checkEnv = [&](bool ambient) {
        const QJsonObject e = lastRecord(record).value(QStringLiteral("env")).toObject();
        QVERIFY(!e.contains(QStringLiteral("VICTORY_KEYS")));
        QVERIFY(!e.contains(QStringLiteral("VICTORY_CONFIG")));
        QCOMPARE(e.value(QStringLiteral("VICTORY_PIPELINE_BOOK")).toString(), QStringLiteral("1"));
        QCOMPARE(e.value(QStringLiteral("VICTORY_TEXTURE_NO_WAIT")).toString(), QStringLiteral("1"));
        QCOMPARE(e.value(QStringLiteral("VICTORY_RELAY")).toString(), QStringLiteral("2"));
        QCOMPARE(e.value(QStringLiteral("VICTORY_CARD_BUFFERS_MIN_KB")).toString(), QStringLiteral("64"));
        QCOMPARE(QDir::cleanPath(QDir::fromNativeSeparators(e.value(QStringLiteral("VICTORY_CACHE_DIR")).toString())), QDir(spec->dataDir()).filePath(QStringLiteral("cache")));
        QCOMPARE(QDir::cleanPath(QDir::fromNativeSeparators(e.value(QStringLiteral("VICTORY_DATA_DIR")).toString())), QDir(spec->dataDir()).filePath(QStringLiteral("data")));
        QCOMPARE(e.value(QStringLiteral("VICTORY_AMBIENT")).toString(), ambient ? QStringLiteral("0.8") : QString());
        QCOMPARE(e.value(QStringLiteral("VICTORY_AMBIENT_AIR")).toString(), ambient ? QStringLiteral("1.5") : QString());
        // QFileInfo compares canonical paths, case-insensitively on Windows (drive letters, short names)
        QCOMPARE(QFileInfo(lastRecord(record).value(QStringLiteral("cwd")).toString()), QFileInfo(spec->installDir()));
    };
    QDir(QDir(spec->dataDir()).filePath(QStringLiteral("cache/pipelines"))).removeRecursively();
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));

    // no pipeline book yet: shaders only
    QStringList steps;
    WarmupRun run = precache(id, game, &steps);
    QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
    QCOMPARE(steps, QStringList{QStringLiteral("Translating shaders")});
    QCOMPARE(run.done, 4210);
    QCOMPARE(run.message, QStringLiteral("Play once with cool_fox to record pipelines; the next warm-up builds them."));
    const QJsonArray shaders = lastRecord(record).value(QStringLiteral("args")).toArray();
    QCOMPARE(shaders.at(0).toString(), QStringLiteral("shaders"));
    QCOMPARE(shaders.at(1).toString(), QStringLiteral("--jobs"));
    QCOMPARE(QDir::cleanPath(QDir::fromNativeSeparators(shaders.at(3).toString())), QDir::cleanPath(game.folder));
    checkEnv(true); // its Play-VIctory.cmd light, on by default
    QVERIFY(!QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("data/victory.toml"))));

    // after a run recorded the book: both steps
    QVERIFY(QDir().mkpath(QDir(spec->dataDir()).filePath(QStringLiteral("cache/pipelines"))));
    QFile book(QDir(spec->dataDir()).filePath(QStringLiteral("cache/pipelines/known-pipelines.bin")));
    QVERIFY(book.open(QIODevice::WriteOnly));
    book.write(QByteArray(2000, '\n'));
    book.close();
    steps.clear();
    run = precache(id, game, &steps);
    QCOMPARE(steps, (QStringList{QStringLiteral("Translating shaders"), QStringLiteral("Building pipelines")}));
    QCOMPARE(run.total, 1996);
    QCOMPARE(lastRecord(record).value(QStringLiteral("args")).toArray().at(1).toString(), QStringLiteral("--used"));

    // the launch: its own exe, always a Series S; the author's ambient light only when switched on
    for (const bool ambient : {false, true}) {
        m_settings->setRunnerOption(id, QStringLiteral("ambient"), ambient);
        RunnerManager runners;
        EmulatorController emu(*m_settings, *m_gate);
        emu.setRunners(&runners);
        QSignalSpy exited(&emu, &EmulatorController::exited);
        QString error;
        QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
        QVERIFY(!exited.wait(1500));
        QVERIFY(emu.isActive());
        const QJsonArray args = lastRecord(record).value(QStringLiteral("args")).toArray();
        QCOMPARE(args.size(), 5);
        QCOMPARE(args.at(0).toString(), QStringLiteral("run"));
        QCOMPARE(QDir::cleanPath(QDir::fromNativeSeparators(args.at(1).toString())), QDir::cleanPath(QDir(game.folder).filePath(game.exe)));
        QCOMPARE(args.at(2).toString(), QStringLiteral("--console"));
        QCOMPARE(args.at(3).toString(), QStringLiteral("series-s"));
        QCOMPARE(args.at(4).toString(), QStringLiteral("--execute"));
        checkEnv(ambient);
        emu.stop();
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Idle, 15000);
    }
    qunsetenv("FAKE_XSEMU_RECORD");
    qunsetenv("VICTORY_KEYS");
    qunsetenv("VICTORY_CONFIG");
}

// The switches a fork offers beyond the launcher's own, and only for the fork that reads one: its
// declaration carries the runner's own default (an empty value) and the form it reads it in, and a
// game's choice reaches that game's run in exactly that form. Nothing is invented for a fork whose
// pin offers no player switch.
// What a run's environment holds for name: expected null means the variable is not set at all.
static bool runGets(const QProcessEnvironment& env, const QString& name, const QString& expected)
{
    return expected.isNull() ? !env.contains(name) : env.contains(name) && env.value(name) == expected;
}

void TestControllers::eachRunnerTakesItsOwnGameSettings()
{
    const auto setting = [](const RunnerSpec& r, const QString& key) -> const RunnerSpec::Setting* {
        for (const RunnerSpec::Setting& s : r.settings) {
            if (s.key == key)
                return &s;
        }
        return nullptr;
    };
    for (const RunnerSpec& r : Runners::curated()) {
        for (const RunnerSpec::Setting& s : r.settings) {
            QVERIFY2(s.labels.size() == s.values.size(), qPrintable(r.id + QLatin1Char(' ') + s.key));
            QVERIFY2(!s.values.isEmpty() && s.values.first().isEmpty(), qPrintable(s.key));
            QCOMPARE(s.values.count(QString()), 1);
            QVERIFY2(s.variable.isEmpty() != s.arguments.isEmpty(), qPrintable(s.key));
            QVERIFY2(!s.label.isEmpty() && !s.description.isEmpty(), qPrintable(s.key));
        }
    }

    // VIctory 7900 XTX at c9c932c reads VICTORY_OUTPUT (resolution.rs) and VICTORY_AMBIENT (ambient.rs)
    const RunnerSpec& xtx = *Runners::find(QStringLiteral("victory-7900xtx"));
    const RunnerSpec::Setting* output = setting(xtx, QStringLiteral("output"));
    QVERIFY(output);
    QCOMPARE(output->variable, QStringLiteral("VICTORY_OUTPUT"));
    QVERIFY(output->arguments.isEmpty());
    QCOMPARE(output->values, (QStringList{QString(), QStringLiteral("1280x720"), QStringLiteral("1664x936"), QStringLiteral("1920x1080"), QStringLiteral("2560x1440"),
                                          QStringLiteral("3840x2160")}));
    QCOMPARE(xtx.options.first().key, QStringLiteral("ambient"));
    QVERIFY(xtx.options.first().on); // its own play script sets it on every run

    // DexNom's 64bd58f has neither: no VICTORY_OUTPUT, and its light is VICTORY_AMBIENT_FALLBACK
    const RunnerSpec& dexnom = *Runners::find(QStringLiteral("victory-dexnom"));
    QVERIFY(setting(dexnom, QStringLiteral("output")));
    QCOMPARE(setting(dexnom, QStringLiteral("output"))->variable, QStringLiteral("VICTORY_NATIVE_1440P"));
    QVERIFY(setting(dexnom, QStringLiteral("ambientFill")));
    QCOMPARE(setting(dexnom, QStringLiteral("ambientFill"))->variable, QStringLiteral("VICTORY_AMBIENT_FALLBACK"));
    QCOMPARE(dexnom.launchArgs, xtx.launchArgs); // the 7900 XTX line; its ray tracing is a variable

    // VIctory-NVIDIA's `play` clears every VICTORY_* variable but its paths and reads its own
    // victory-settings.txt over its --fps/--dlss/--framegen flags, so only its `--set` (applied after
    // that file, play.rs settings()) is offered: the frame cap, as the switch the layer reads
    const RunnerSpec& nv = *Runners::find(QStringLiteral("victory-nvidia"));
    const RunnerSpec::Setting* fps = setting(nv, QStringLiteral("fps"));
    QVERIFY(fps);
    QVERIFY(fps->variable.isEmpty());
    QCOMPARE(fps->arguments, (QStringList{QStringLiteral("--set"), QStringLiteral("VICTORY_FRAME_INTERVAL_US={value}")}));
    QCOMPARE(fps->values, (QStringList{QString(), QStringLiteral("33333"), QStringLiteral("16667"), QStringLiteral("8333")})); // 30, 60 and 120 a second
    QCOMPARE(nv.settings.size(), 1);
    QVERIFY(!setting(nv, QStringLiteral("output")));

    // xvalkyrie's `exec` takes --api under the key "backend", OpenScarlett's `run` takes --backend;
    // OpenScarlett's console comes from OPENSCARLETT_CONSOLE_TYPE (kernelx_shim.cpp), in xcl.toml's spelling
    const RunnerSpec& xv = *Runners::find(QStringLiteral("xvalkyrie"));
    const RunnerSpec& os = *Runners::find(QStringLiteral("openscarlett"));
    QCOMPARE(setting(xv, QStringLiteral("backend"))->values, (QStringList{QString(), QStringLiteral("d3d11"), QStringLiteral("d3d12"), QStringLiteral("vulkan")}));
    QCOMPARE(setting(os, QStringLiteral("backend"))->values, (QStringList{QString(), QStringLiteral("d3d12"), QStringLiteral("vulkan")}));
    QCOMPARE(os.environment.first(), qMakePair(QStringLiteral("OPENSCARLETT_CONSOLE_TYPE"), QStringLiteral("{consoleType}")));
    QCOMPARE(os.processEnvironment(os.tokens({}, {}, {}, QStringLiteral("anaconda"), 0), {}).value(QStringLiteral("OPENSCARLETT_CONSOLE_TYPE")),
             QStringLiteral("anaconda"));
    QCOMPARE(os.processEnvironment(os.tokens({}, {}, {}, QStringLiteral("lockhart"), 0), {}).value(QStringLiteral("OPENSCARLETT_CONSOLE_TYPE")),
             QStringLiteral("lockhart"));

    // cool_fox keeps the one switch it had
    const RunnerSpec& f = *Runners::find(QStringLiteral("coolfox"));
    QCOMPARE(f.options.first().key, QStringLiteral("ambient"));
    const RunnerSpec& legacy = *Runners::find(Runners::kProtocolCore);
    QVERIFY(legacy.settings.isEmpty());
    QVERIFY(legacy.options.isEmpty());

    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const QString record = m_dir->filePath(QStringLiteral("record-settings.jsonl"));
    QFile::remove(record);
    qputenv("FAKE_XSEMU_RECORD", record.toUtf8());

    // 7900 XTX: the output size is the game's, and only when it chose one the fork declares
    installFakeRunner(xtx.id);
    QJsonObject got;
    const auto launch = [&](const RunnerSpec& spec) {
        m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), spec.id);
        RunnerManager runners;
        EmulatorController emu(*m_settings, *m_gate);
        emu.setRunners(&runners);
        QSignalSpy exited(&emu, &EmulatorController::exited);
        QString error;
        QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
        QVERIFY(!exited.wait(1500));
        QVERIFY(emu.isActive());
        emu.stop();
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Idle, 15000);
        got = lastRecord(record);
    };
    m_settings->setGameOverride(game.titleId(), QStringLiteral("output"), QStringLiteral("2560x1440"));
    launch(xtx);
    QCOMPARE(got.value(QStringLiteral("env")).toObject().value(QStringLiteral("VICTORY_OUTPUT")).toString(), QStringLiteral("2560x1440"));
    QCOMPARE(got.value(QStringLiteral("args")).toArray().size(), 5); // the fork's own command line, unchanged
    m_settings->setGameOverride(game.titleId(), QStringLiteral("output"), QStringLiteral("1234x567"));
    QFile::remove(record);
    launch(xtx);
    QVERIFY(!got.value(QStringLiteral("env")).toObject().contains(QStringLiteral("VICTORY_OUTPUT")));
    m_settings->clearGameOverride(game.titleId(), QStringLiteral("output"));

    // VIctory-NVIDIA: the game's frame cap goes after its own `play` line, as the switch that wins
    // over what its F1 menu saved
    installFakeRunner(nv.id);
    m_settings->setGameOverride(game.titleId(), QStringLiteral("fps"), QStringLiteral("16667")); // 60 a second
    QFile::remove(record);
    launch(nv);
    QStringList args;
    for (const QJsonValue& a : got.value(QStringLiteral("args")).toArray())
        args << a.toString();
    QCOMPARE(args, (QStringList{QStringLiteral("play"), QDir::toNativeSeparators(QDir(game.folder).filePath(game.exe)), QStringLiteral("--series-s"),
                                QStringLiteral("--set"), QStringLiteral("VICTORY_FRAME_INTERVAL_US=16667")}));
    QVERIFY(!got.value(QStringLiteral("env")).toObject().contains(QStringLiteral("VICTORY_OUTPUT")));
    qunsetenv("FAKE_XSEMU_RECORD");
}

void TestControllers::checkRunsGet(const QString& id, const QString& deviceType, const QList<SettingCase>& settings, const QList<OptionCase>& options)
{
    const RunnerSpec* r = Runners::find(id);
    QVERIFY2(r, qPrintable(id));
    const auto tokens = r->tokens(QStringLiteral("C:/g"), QStringLiteral("C:/g/game_scarlett_master.exe"), QStringLiteral("T"), deviceType, 0);
    const QStringList launch = RunnerSpec::expand(r->launchArgs, tokens);
    const auto env = [&](const QHash<QString, bool>& choices, const QVariantMap& overrides) { return r->processEnvironment(tokens, choices, false, overrides); };
    const auto shown = [](const QProcessEnvironment& e, const QString& name) { return name + (e.contains(name) ? QLatin1Char('=') + e.value(name) : QStringLiteral(" unset")); };

    QCOMPARE(r->settings.size(), settings.size());
    for (const SettingCase& c : settings) {
        const auto s = std::find_if(r->settings.begin(), r->settings.end(), [&c](const RunnerSpec::Setting& each) { return each.key == c.key; });
        QVERIFY2(s != r->settings.end(), qPrintable(c.key));
        QCOMPARE(s->variable, c.variable);
        QVERIFY2(s->arguments.isEmpty(), qPrintable(c.key));
        QCOMPARE(s->values.first(), QString());
        QCOMPARE(s->labels.size(), s->values.size());
        QVERIFY2(s->description.contains(c.variable), qPrintable(c.key)); // the tooltip names what it sets
        QVERIFY2(s->values.contains(c.value), qPrintable(c.key));
        // no choice: the runner's own value, or nothing at all
        QCOMPARE(r->runArguments(tokens, {}, {}), launch);
        const QProcessEnvironment plain = env({}, {});
        QVERIFY2(runGets(plain, c.variable, c.atDefault), qPrintable(c.key + QLatin1Char(' ') + shown(plain, c.variable)));
        // a choice: the variable, and the same command line
        const QVariantMap chosen{{c.key, c.value}};
        QCOMPARE(r->runArguments(tokens, {}, chosen), launch);
        const QProcessEnvironment picked = env({}, chosen);
        QVERIFY2(runGets(picked, c.variable, c.value), qPrintable(c.key + QLatin1Char(' ') + shown(picked, c.variable)));
    }

    QCOMPARE(r->options.size(), options.size());
    for (const OptionCase& c : options) {
        const auto o = std::find_if(r->options.begin(), r->options.end(), [&c](const RunnerSpec::Option& each) { return each.key == c.key; });
        QVERIFY2(o != r->options.end(), qPrintable(c.key));
        QCOMPARE(o->on, c.on);
        QVERIFY2(o->arguments.isEmpty() && o->offArguments.isEmpty(), qPrintable(c.key));
        QVERIFY2(!o->label.isEmpty() && !o->description.isEmpty(), qPrintable(c.key));
        const auto check = [&](const QHash<QString, bool>& choices, bool on) {
            QCOMPARE(r->runArguments(tokens, choices, {}), launch);
            const QProcessEnvironment e = env(choices, {});
            for (const auto& [name, value] : on ? c.whenOn : c.whenOff)
                QVERIFY2(runGets(e, name, value), qPrintable(c.key + (on ? QStringLiteral(" on: ") : QStringLiteral(" off: ")) + shown(e, name)));
        };
        check({}, c.on); // nothing chosen: its default
        check({{c.key, true}}, true);
        check({{c.key, false}}, false);
    }
}

// VIctory 7900 XTX: its author's play.ps1 profile on every run, its -Safe and -RayTracing as switches,
// and the title-side choices of victory-loader as per-game settings.
void TestControllers::xtxSettingsReachItsRuns()
{
    const QString none;
    const QStringList profile = {QStringLiteral("VICTORY_TEXTURE_NO_WAIT=1"), QStringLiteral("VICTORY_RELAY=2"), QStringLiteral("VICTORY_WIDE_BACK=1"),
                                 QStringLiteral("VICTORY_CARD_REHASH_RUNS=1"), QStringLiteral("VICTORY_JOIN_COPIES=1"), QStringLiteral("VICTORY_INDIRECT_WINDOW=1"),
                                 QStringLiteral("VICTORY_RELAY_COPY=1"), QStringLiteral("VICTORY_CARD_STEPS=2"), QStringLiteral("VICTORY_INDIRECT_BATCH=2"),
                                 QStringLiteral("VICTORY_MAP_THREADS=1"), QStringLiteral("VICTORY_TITLE_PRIORITIES=0"), QStringLiteral("VICTORY_CARD_AWAKE=1"),
                                 QStringLiteral("VICTORY_SHOW_AFTER=1"), QStringLiteral("VICTORY_THIN=1"), QStringLiteral("VICTORY_JOIN_PARTS=8"),
                                 QStringLiteral("VICTORY_UPLOAD_AHEAD=1"), QStringLiteral("VICTORY_LOG=warn"), QStringLiteral("VICTORY_PIPELINE_BOOK=1")};
    const RunnerSpec* r = Runners::find(QStringLiteral("victory-7900xtx"));
    QVERIFY(r);
    const auto tokens = r->tokens(QStringLiteral("C:/g"), QStringLiteral("C:/g/game_scarlett_master.exe"), QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    const QProcessEnvironment env = r->processEnvironment(tokens, {}, false, {});
    for (const QString& entry : profile) {
        const QString name = entry.section(QLatin1Char('='), 0, 0);
        QVERIFY2(runGets(env, name, entry.section(QLatin1Char('='), 1)), qPrintable(entry + QStringLiteral(" got ") + env.value(name)));
    }
    QVERIFY(!env.contains(QStringLiteral("VICTORY_D3D12_DRED"))); // a diagnostics switch, left out
    QCOMPARE(r->runArguments(tokens, {}, {}),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(QStringLiteral("C:/g/game_scarlett_master.exe")), QStringLiteral("--execute"), QStringLiteral("--console"),
                          QStringLiteral("series-x")}));

    checkRunsGet(r->id, QStringLiteral("anaconda"),
                 {{QStringLiteral("output"), QStringLiteral("1664x936"), QStringLiteral("VICTORY_OUTPUT"), none},
                  {QStringLiteral("renderScale"), QStringLiteral("1.0"), QStringLiteral("VICTORY_RENDER_SCALE"), none},
                  {QStringLiteral("fps"), QStringLiteral("16.667"), QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), none},
                  {QStringLiteral("textures"), QStringLiteral("1"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), none},
                  {QStringLiteral("windowMax"), QStringLiteral("1920x1080"), QStringLiteral("VICTORY_WINDOW_MAX"), none}},
                 {{QStringLiteral("ambient"), true,
                   {{QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")}, {QStringLiteral("VICTORY_AMBIENT_AIR"), none}},
                   {{QStringLiteral("VICTORY_AMBIENT"), none}}},
                  // -Safe: the two it turns off, and the three it leaves out back at their defaults
                  {QStringLiteral("safe"), false,
                   {{QStringLiteral("VICTORY_UNDER_WIDE"), QStringLiteral("0")}, {QStringLiteral("VICTORY_LAND_ECHO"), QStringLiteral("0")},
                    {QStringLiteral("VICTORY_THIN"), QStringLiteral("0")}, {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("1")},
                    {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("0")}, {QStringLiteral("VICTORY_RELAY"), QStringLiteral("2")}},
                   {{QStringLiteral("VICTORY_UNDER_WIDE"), none}, {QStringLiteral("VICTORY_LAND_ECHO"), none},
                    {QStringLiteral("VICTORY_THIN"), QStringLiteral("1")}, {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("8")},
                    {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("1")}}},
                  {QStringLiteral("rayTracing"), false, {{QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_BVH_BUILDER"), none}}},
                  {QStringLiteral("panel"), false, {{QStringLiteral("VICTORY_PANEL"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_PANEL"), none}}}});
}

// The runners whose GitHub homes are gone (404, or the DMCA block's 451) come from their copies on
// the community mirror: the repository the card names and asks for updates, every Git source, and the files a
// build fetches. The runners GitHub still serves keep it first, with the copy after it. This feed keeps
// every curated source as it ships.
void TestControllers::runnersGitHubLostComeFromTheirCopies()
{
    const QString mirror = QStringLiteral("https://git.gtahub.st/");
    for (const char* id : {"victory-7900xtx", "victory-dexnom", "coolfox"}) {
        const RunnerSpec* r = Runners::find(QLatin1String(id));
        QVERIFY2(r, id);
        QCOMPARE(r->forge, QStringLiteral("https://git.gtahub.st"));
        QVERIFY2(r->sourceLabel().startsWith(QLatin1String("community mirror: github/")), qPrintable(r->sourceLabel()));
        QVERIFY2(r->cloneUrl().startsWith(mirror), qPrintable(r->cloneUrl()));
        QVERIFY2(r->fetchUrls().contains(r->cloneUrl()), id);
        QVERIFY2(!r->author.isEmpty(), id); // the copy's path ("github/<owner>--<name>") names no owner to show
        for (const RunnerSpec::Fetch& fetch : r->fetches)
            QVERIFY2(fetch.url.startsWith(mirror), qPrintable(fetch.url));
    }
    // GitHub has no source of these two left: every one is a copy
    for (const char* id : {"victory-7900xtx", "victory-dexnom"}) {
        for (const QString& url : Runners::find(QLatin1String(id))->fetchUrls())
            QVERIFY2(url.startsWith(mirror), qPrintable(url));
    }
    QCOMPARE(Runners::find(QStringLiteral("victory-dexnom"))->fetches.size(), 1);
    for (const char* id : {"mandy", "victory-lite"}) {
        const RunnerSpec* r = Runners::find(QLatin1String(id));
        QVERIFY2(r && r->forge.isEmpty(), id);
        const QStringList urls = r->fetchUrls();
        QCOMPARE(urls.size(), 2);
        QCOMPARE(urls.first(), r->cloneUrl());
        QVERIFY2(urls.first().startsWith(QLatin1String("https://github.com/")), qPrintable(urls.first()));
        QVERIFY2(urls.last().startsWith(mirror), qPrintable(urls.last()));
    }
}

// VIctory (DexNom): no --no-rt on any command line, so ray tracing is VICTORY_RAY_TRACING, off unless the
// game picks it; victory-play's other flags reach run as the variables they become.
void TestControllers::dexnomSettingsReachItsRuns()
{
    const QString none;
    const RunnerSpec* r = Runners::find(QStringLiteral("victory-dexnom"));
    QVERIFY(r);
    const QString gameDir = QStringLiteral("C:/g");
    const auto tokens = r->tokens(gameDir, QStringLiteral("C:/g/game_scarlett_master.exe"), QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QCOMPARE(r->runArguments(tokens, {}, {}),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(QStringLiteral("C:/g/game_scarlett_master.exe")), QStringLiteral("--execute"), QStringLiteral("--console"),
                          QStringLiteral("series-x")}));
    // its warm-up reads the same variable, so it translates for the mode the game runs in
    QCOMPARE(r->precache.size(), 1);
    const QStringList warm = RunnerSpec::expand(r->precache.first().args, tokens);
    QCOMPARE(warm.size(), 4);
    QCOMPARE(warm.mid(0, 2), (QStringList{QStringLiteral("warm"), QStringLiteral("--jobs")}));
    QCOMPARE(QDir::fromNativeSeparators(warm.last()), gameDir);
    const QProcessEnvironment env = r->processEnvironment(tokens, {}, false, {});
    QVERIFY(runGets(env, QStringLiteral("VICTORY_LOG"), QStringLiteral("warn")));

    checkRunsGet(r->id, QStringLiteral("anaconda"),
                 {{QStringLiteral("rayTracing"), QStringLiteral("static-bvh"), QStringLiteral("VICTORY_RAY_TRACING"), QStringLiteral("0")},
                  {QStringLiteral("ambientFill"), QStringLiteral("0"), QStringLiteral("VICTORY_AMBIENT_FALLBACK"), none},
                  {QStringLiteral("output"), QStringLiteral("1"), QStringLiteral("VICTORY_NATIVE_1440P"), none},
                  {QStringLiteral("scene1080"), QStringLiteral("1"), QStringLiteral("VICTORY_RENDER_1080P"), none},
                  {QStringLiteral("textures"), QStringLiteral("1"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), none}},
                 {{QStringLiteral("localGpuMemory"), false, {{QStringLiteral("VICTORY_LOCAL_GPU_INPUTS"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_LOCAL_GPU_INPUTS"), none}}},
                  {QStringLiteral("hud"), true, {{QStringLiteral("VICTORY_DEBUG_HUD"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_DEBUG_HUD"), none}}}});
    QVERIFY(runGets(r->processEnvironment(tokens, {}, false, {{QStringLiteral("rayTracing"), QStringLiteral("1")}}), QStringLiteral("VICTORY_RAY_TRACING"), QStringLiteral("1")));
}

// cool_fox: its Play-VIctory.cmd light on by default, its texture loading per game.
void TestControllers::coolfoxSettingsReachItsRuns()
{
    const QString none;
    checkRunsGet(QStringLiteral("coolfox"), QStringLiteral("lockhart"),
                 {{QStringLiteral("textures"), QStringLiteral("0"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("1")},
                  {QStringLiteral("windowMax"), QStringLiteral("2560x1440"), QStringLiteral("VICTORY_WINDOW_MAX"), none}},
                 {{QStringLiteral("ambient"), true,
                   {{QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")}, {QStringLiteral("VICTORY_AMBIENT_AIR"), QStringLiteral("1.5")}},
                   {{QStringLiteral("VICTORY_AMBIENT"), none}, {QStringLiteral("VICTORY_AMBIENT_AIR"), none}}},
                  {QStringLiteral("rayTracing"), false, {{QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_BVH_BUILDER"), none}}}});
}

// VIctory-LITE: its Play-4GB-VRAM.cmd values stay the defaults; its HUD and its 8gb profile are switches.
void TestControllers::liteSettingsReachItsRuns()
{
    const QString none;
    const RunnerSpec* lite = Runners::find(QStringLiteral("victory-lite"));
    QVERIFY(lite);
    // the HUD is the switch's, not the profile's, so a player can start without it
    QVERIFY(std::none_of(lite->environment.begin(), lite->environment.end(), [](const QPair<QString, QString>& e) { return e.first == QLatin1String("VICTORY_PANEL"); }));
    QVERIFY(!lite->settings.at(1).values.contains(QStringLiteral("1280x720"))); // the display-mode trap its README warns of
    checkRunsGet(lite->id, QStringLiteral("lockhart"),
                 {{QStringLiteral("renderScale"), QStringLiteral("0.75"), QStringLiteral("VICTORY_RENDER_SCALE"), QStringLiteral("0.5")},
                  {QStringLiteral("displayMode"), QStringLiteral("2560x1440"), QStringLiteral("VICTORY_DISPLAY_MODE"), QStringLiteral("1920x1080")},
                  {QStringLiteral("textureMaxDim"), QStringLiteral("0"), QStringLiteral("VICTORY_TEXTURE_MAX_DIM"), QStringLiteral("512")},
                  {QStringLiteral("texturePressure"), QStringLiteral("0"), QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP"), QStringLiteral("1")},
                  {QStringLiteral("sharpen"), QStringLiteral("0"), QStringLiteral("VICTORY_SHARPEN"), QStringLiteral("0.55")},
                  {QStringLiteral("aniso"), QStringLiteral("16"), QStringLiteral("VICTORY_MAX_ANISO"), QStringLiteral("4")},
                  {QStringLiteral("ambient"), QStringLiteral("0.7"), QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("1.0")},
                  {QStringLiteral("mouseSens"), QStringLiteral("1.5"), QStringLiteral("VICTORY_MOUSE_SENS"), none},
                  {QStringLiteral("invertY"), QStringLiteral("1"), QStringLiteral("VICTORY_MOUSE_INVERT_Y"), none},
                  {QStringLiteral("windowMax"), QStringLiteral("1280x720"), QStringLiteral("VICTORY_WINDOW_MAX"), none}},
                 {{QStringLiteral("panel"), true, {{QStringLiteral("VICTORY_PANEL"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_PANEL"), none}}},
                  // Play-4GB-VRAM.cmd 8gb, over the 16 GB profile's values
                  {QStringLiteral("ram8gb"), false,
                   {{QStringLiteral("VICTORY_DYNAMIC_SLOTS"), QStringLiteral("262144")}, {QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("64")},
                    {QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("128")}, {QStringLiteral("VICTORY_WINDOW_IDLE_MS"), QStringLiteral("1500")},
                    {QStringLiteral("VICTORY_SEND_SPARE_MB"), QStringLiteral("16")}},
                   {{QStringLiteral("VICTORY_DYNAMIC_SLOTS"), QStringLiteral("524288")}, {QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("256")},
                    {QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("512")}, {QStringLiteral("VICTORY_WINDOW_IDLE_MS"), QStringLiteral("2000")},
                    {QStringLiteral("VICTORY_SEND_SPARE_MB"), QStringLiteral("32")}}}});
}

// Foxhound: the v0.8.2 base set its launcher tests, and the rest of that launcher's settings per game.
void TestControllers::foxhoundSettingsReachItsRuns()
{
    const QString none;
    const RunnerSpec* fh = Runners::find(QStringLiteral("foxhound"));
    QVERIFY(fh);
    const auto tokens = fh->tokens(QStringLiteral("C:/g"), QStringLiteral("C:/g/game_scarlett_master.exe"), QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    const QProcessEnvironment env = fh->processEnvironment(tokens, {}, false, {});
    for (const QString& name : {QStringLiteral("VICTORY_SUBMIT_SPLIT"), QStringLiteral("VICTORY_ASK_FIRST"), QStringLiteral("VICTORY_OFF_LINE")})
        QVERIFY2(runGets(env, name, QStringLiteral("1")), qPrintable(name));
    const QString leaveOut = env.value(QStringLiteral("VICTORY_LEAVE_OUT"));
    QVERIFY(!leaveOut.isEmpty());
    const QString water = leaveOut + QStringLiteral(",5dc3b25986622949,6f225b641c5b0708"); // the profile's two, then the water's
    checkRunsGet(fh->id, QStringLiteral("anaconda"),
                 {{QStringLiteral("native1440"), QStringLiteral("1"), QStringLiteral("VICTORY_NATIVE_1440P"), none},
                  {QStringLiteral("dlssMode"), QStringLiteral("ultraperformance"), QStringLiteral("VICTORY_DLSS_MODE"), QStringLiteral("quality")},
                  {QStringLiteral("framegen"), QStringLiteral("1"), QStringLiteral("VICTORY_FRAMEGEN"), none},
                  {QStringLiteral("fps"), QStringLiteral("25"), QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), none},
                  {QStringLiteral("vram"), QStringLiteral("8192"), QStringLiteral("VICTORY_VRAM_BUDGET_MB"), none},
                  {QStringLiteral("textures"), QStringLiteral("1"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND"), QStringLiteral("0")},
                  {QStringLiteral("display"), QStringLiteral("fullscreen"), QStringLiteral("VICTORY_DISPLAY"), none},
                  {QStringLiteral("ambient"), QStringLiteral("1.3"), QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("0.8")},
                  {QStringLiteral("water"), water, QStringLiteral("VICTORY_LEAVE_OUT"), leaveOut},
                  {QStringLiteral("multiFrameGen"), QStringLiteral("4"), QStringLiteral("VICTORY_FRAMEGEN_FRAMES"), none},
                  {QStringLiteral("scene1080"), QStringLiteral("1"), QStringLiteral("VICTORY_RENDER_1080P"), none},
                  {QStringLiteral("adapter"), QStringLiteral("NVIDIA"), QStringLiteral("VICTORY_ADAPTER"), none},
                  {QStringLiteral("tearing"), QStringLiteral("0"), QStringLiteral("VICTORY_TEARING"), none}},
                 {{QStringLiteral("dlss"), true, {{QStringLiteral("VICTORY_DLSS"), QStringLiteral("1")}}, {{QStringLiteral("VICTORY_DLSS"), none}}}});
}

// Kelvaroq's two switches are variables Kelvaroq.exe sets before it starts the engine: its smaller-PC
// tier of the Automatic profile and its --experimental-render set. Both off leave the engine's own.
// (Here, not in tst_runners: that test re-pins Kelvaroq at a stand-in asset, which drops its options.)
void TestControllers::kelvaroqOptionsReachItsRuns()
{
    const RunnerSpec* k = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(k);
    const auto tokens = k->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    QStringList keys;
    for (const RunnerSpec::Option& o : k->options) {
        keys << o.key;
        QVERIFY2(!o.on, qPrintable(o.key));
        QVERIFY2(!o.description.isEmpty(), qPrintable(o.key));
        QVERIFY2(o.arguments.isEmpty() && o.offArguments.isEmpty(), qPrintable(o.key)); // the engine's run reads its environment
    }
    QCOMPARE(keys, (QStringList{QStringLiteral("smallPc"), QStringLiteral("experimentalRender")}));
    QVERIFY(k->settings.isEmpty());

    const QStringList small{QStringLiteral("VICTORY_TEXTURE_STAGE_MB"), QStringLiteral("VICTORY_CARD_BUFFERS_MB"), QStringLiteral("VICTORY_QUEUE2_LANDING_MB")};
    const QStringList flags{QStringLiteral("VICTORY_RECYCLE_COMPARE_SLOTS"), QStringLiteral("VICTORY_GPU_CONSTANT_FILLS"), QStringLiteral("VICTORY_TEXTURE_NO_WAIT"),
                            QStringLiteral("VICTORY_TEXTURE_SCOPED_REMAP"), QStringLiteral("VICTORY_DESCRIPTOR_SYNC_BATCH"), QStringLiteral("VICTORY_ROOT_BIND_CACHE"),
                            QStringLiteral("VICTORY_RELAY_COPY_RUNS"), QStringLiteral("VICTORY_PIPELINE_EARLY_WITHOUT_LIBRARY"), QStringLiteral("VICTORY_SCOPED_CARD_BARRIERS")};
    const QStringList experimental = QStringList{QStringLiteral("VICTORY_GPU_UPLOAD_READONLY_MB"), QStringLiteral("VICTORY_CARD_READONLY_MB")} + flags;

    const QProcessEnvironment defaults = k->processEnvironment(tokens, {}, false);
    for (const QString& name : small + experimental)
        QVERIFY2(!defaults.contains(name), qPrintable(name));

    const QProcessEnvironment smaller = k->processEnvironment(tokens, {{QStringLiteral("smallPc"), true}}, false);
    QCOMPARE(smaller.value(QStringLiteral("VICTORY_TEXTURE_STAGE_MB")), QStringLiteral("64"));
    QCOMPARE(smaller.value(QStringLiteral("VICTORY_CARD_BUFFERS_MB")), QStringLiteral("256"));
    QCOMPARE(smaller.value(QStringLiteral("VICTORY_QUEUE2_LANDING_MB")), QStringLiteral("32"));
    for (const QString& name : experimental)
        QVERIFY2(!smaller.contains(name), qPrintable(name));

    const QProcessEnvironment tested = k->processEnvironment(tokens, {{QStringLiteral("experimentalRender"), true}}, false);
    QCOMPARE(tested.value(QStringLiteral("VICTORY_GPU_UPLOAD_READONLY_MB")), QStringLiteral("256"));
    QCOMPARE(tested.value(QStringLiteral("VICTORY_CARD_READONLY_MB")), QStringLiteral("128"));
    for (const QString& name : flags)
        QCOMPARE(tested.value(name), QStringLiteral("1"));
    for (const QString& name : small)
        QVERIFY2(!tested.contains(name), qPrintable(name));
    QCOMPARE(tested.value(QStringLiteral("VICTORY_LOG")), QStringLiteral("info")); // its fixed set stays

    // neither is an argument: the command line stays the engine's run line
    QCOMPARE(k->runArguments(tokens, {{QStringLiteral("smallPc"), true}, {QStringLiteral("experimentalRender"), true}}, {}), RunnerSpec::expand(k->launchArgs, tokens));
}

void TestControllers::warmupFinishesThroughEveryPhase()
{
    WarmupController w(*m_settings, *m_gate);
    QStringList phases;
    connect(&w, &WarmupController::progressChanged, this, [&] {
        if (!w.progress().phase.isEmpty() && (phases.isEmpty() || phases.last() != w.progress().phase))
            phases << w.progress().phase;
    });
    QSignalSpy finished(&w, &WarmupController::finished);
    QString error;
    QVERIFY2(w.start(false, fixtureGame(QStringLiteral("Signal Garden")), &error), qPrintable(error));
    QCOMPARE(m_gate->owner(), ProcessGate::Owner::Warmup);
    QVERIFY2(finished.wait(20000), qPrintable(QStringLiteral("state %1 phase %2 done %3 stderr %4").arg(int(w.state())).arg(w.progress().phase).arg(w.progress().done).arg(w.stderrTail().join(QLatin1Char('|')))));
    QCOMPARE(w.state(), WarmupController::State::Finished);
    QCOMPARE(phases, WarmupController::phases());
    QCOMPARE(w.progress().targets, 3120 + 96);
    QVERIFY(m_gate->isFree());
    const QList<WarmupRun> runs = m_settings->recentWarmups();
    QCOMPARE(runs.size(), 1);
    QCOMPARE(runs.first().result, WarmupRun::Result::Finished);
    QCOMPARE(runs.first().titleId, QStringLiteral("NorthwindInteractive.SignalGarden"));
    QVERIFY(runs.first().done > 3000);
    // what a pass leaves is what it failed to build: the fake fails a random pipeline every so often
    QCOMPARE(runs.first().left, runs.first().failed);
    // the pass is over, so no checkpoint offers to continue it: only the builds it could not make are
    // left for a later pass
    QVERIFY(!m_settings->warmupInFlight().has_value());
    QCOMPARE(WarmupController::resumable(runs, m_settings->warmupInFlight(), runs.first().titleId, QString(), {}).has_value(),
             runs.first().left > 0);
}

void TestControllers::warmupFailureKeepsWhatItBuilt()
{
    qputenv("FAKE_XSEMU_SCENARIO", "warmup_fail");
    WarmupController w(*m_settings, *m_gate);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(false, fixtureGame(QStringLiteral("Signal Garden"))));
    QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
    QCOMPARE(w.state(), WarmupController::State::Failed);
    const WarmupRun run = *w.lastRun();
    // a crash has no done line: what the pass built is what its last progress line said, and what it
    // left is unknown rather than zero, so the page cannot claim a count it does not have
    QVERIFY2(run.done > 0, qPrintable(QStringLiteral("done %1").arg(run.done)));
    QCOMPARE(run.left, qint64(-1));
    QVERIFY(run.message.contains(QStringLiteral("driver compile")));
    // a failed pass left a record the Warm-up page can offer Continue from
    const auto resume = WarmupController::resumable(m_settings->recentWarmups(), m_settings->warmupInFlight(),
                                                   run.titleId, QString(), {});
    QVERIFY(resume.has_value());
    QCOMPARE(resume->built, qint64(-1)); // a crash has no build count, only the phase it reached
    QVERIFY(!resume->full);
    // and the launcher is usable again: the gate is free for Play or another pass
    QVERIFY(m_gate->isFree());
}

void TestControllers::warmupContinueBuildsOnlyWhatIsLeft()
{
    // the cache the fake keeps its built count in, so it can go on from an earlier pass as the real
    // emulator's driver blobs do
    QTemporaryDir cache;
    QVERIFY(cache.isValid());
    qputenv("XCL_DXIL_CACHE", cache.path().toUtf8());
    const auto restoreCache = qScopeGuard([] { qunsetenv("XCL_DXIL_CACHE"); });
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    qint64 firstTargets = 0;
    qint64 builtFirst = 0;
    {
        qputenv("FAKE_XSEMU_SCENARIO", "warmup_fail");
        WarmupController w(*m_settings, *m_gate);
        QSignalSpy finished(&w, &WarmupController::finished);
        QVERIFY(w.start(false, game));
        QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
        QCOMPARE(w.state(), WarmupController::State::Failed);
        firstTargets = w.progress().targets;
        builtFirst = w.lastRun() ? w.lastRun()->done : 0;
        QVERIFY(firstTargets > 0);
        QVERIFY(builtFirst > 0);
        QVERIFY(builtFirst < firstTargets);
    }
    const auto resume = WarmupController::resumable(m_settings->recentWarmups(), m_settings->warmupInFlight(), game.titleId(), QString(), {});
    QVERIFY(resume.has_value());
    qputenv("FAKE_XSEMU_SCENARIO", "ok");
    {
        WarmupController w(*m_settings, *m_gate);
        QSignalSpy finished(&w, &WarmupController::finished);
        QSignalSpy progress(&w, &WarmupController::progressChanged);
        QVERIFY(w.start(resume->full, game));
        QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
        QCOMPARE(w.state(), WarmupController::State::Finished);
        // the second pass is offered only what the first one did not build
        const qint64 left = firstTargets - builtFirst;
        QVERIFY2(qAbs(w.progress().targets - left) <= 200,
                 qPrintable(QStringLiteral("first pass %1, built %2, so about %3 left; the second pass took %4").arg(firstTargets).arg(builtFirst).arg(left).arg(w.progress().targets)));
        QVERIFY(w.progress().targets < firstTargets / 2);
        QVERIFY(w.lastRun()->left >= 0);
    }
}

void TestControllers::warmupFinishedWithLeftoversIsNotAFailure()
{
    // exit code 1 says some builds failed, not that the pass did not run: the game builds those when
    // it needs them, and Continue goes on with them
    qputenv("FAKE_XSEMU_SCENARIO", "warmup_partial");
    WarmupController w(*m_settings, *m_gate);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(false, fixtureGame(QStringLiteral("Signal Garden"))));
    QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
    QCOMPARE(w.state(), WarmupController::State::Finished);
    const WarmupRun run = *w.lastRun();
    QCOMPARE(run.exitCode, 1);
    QVERIFY(run.failed > 0);
    QVERIFY(run.left > 0);
    QCOMPARE(m_settings->recentWarmups().first().result, WarmupRun::Result::Finished);
    // the pass went through everything, but the builds it could not make are still there to try again
    const auto resume = WarmupController::resumable(m_settings->recentWarmups(), m_settings->warmupInFlight(), run.titleId, QString(), {});
    QVERIFY(resume.has_value());
    QCOMPARE(resume->left, run.left);
}

void TestControllers::warmupResumeSurvivesTheLauncherClosing()
{
    // the launcher closing mid-pass kills the tree and never sees the result: the checkpoint it wrote
    // while the pass ran is what offers Continue next time
    qputenv("FAKE_XSEMU_TICK_MS", "40");
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    {
        WarmupController w(*m_settings, *m_gate);
        QVERIFY(w.start(false, game));
        QTRY_VERIFY_WITH_TIMEOUT(w.progress().phase == QLatin1String("bound") && w.progress().passDone > 100, 10000);
    }
    qputenv("FAKE_XSEMU_TICK_MS", "5");
    m_gate->release(ProcessGate::Owner::Warmup); // the launcher that held it is gone too
    QVERIFY(m_settings->recentWarmups().isEmpty());
    const auto pass = m_settings->warmupInFlight();
    QVERIFY2(pass.has_value(), "a pass the launcher did not see the end of leaves a checkpoint");
    QCOMPARE(pass->titleId, game.titleId());
    QVERIFY(!pass->phase.isEmpty());
    QVERIFY(!pass->full);
    // and it is what Continue runs, before any recorded run: the phase it had reached, and no count,
    // because progress counts pipelines the pass dealt with rather than pipelines it built
    const auto resume = WarmupController::resumable(m_settings->recentWarmups(), m_settings->warmupInFlight(), game.titleId(), QString(), {});
    QVERIFY(resume.has_value());
    QCOMPARE(resume->built, qint64(-1));
    QCOMPARE(resume->phase, pass->phase);
    // a pass that runs to its end drops it
    {
        WarmupController w(*m_settings, *m_gate);
        QSignalSpy finished(&w, &WarmupController::finished);
        QVERIFY(w.start(resume->full, game));
        QVERIFY2(finished.wait(20000), qPrintable(w.stderrTail().join(QLatin1Char('|'))));
    }
    QVERIFY(!m_settings->warmupInFlight().has_value());
}

void TestControllers::warmupCancel()
{
    qputenv("FAKE_XSEMU_TICK_MS", "40");
    WarmupController w(*m_settings, *m_gate);
    QSignalSpy progress(&w, &WarmupController::progressChanged);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(true, {}));
    QVERIFY(progress.wait(5000));
    w.cancel();
    QVERIFY(w.cancelRequested());
    QVERIFY(finished.wait(10000));
    QCOMPARE(w.state(), WarmupController::State::Cancelled);
    QVERIFY(w.doneLine().has_value());
    QVERIFY(w.doneLine()->cancelled);
    QVERIFY(w.progress().full);
    qputenv("FAKE_XSEMU_TICK_MS", "5");
}

void TestControllers::warmupFailure()
{
    qputenv("FAKE_XSEMU_SCENARIO", "warmup_fail");
    WarmupController w(*m_settings, *m_gate);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(false, {}));
    QVERIFY(finished.wait(20000));
    QCOMPARE(w.state(), WarmupController::State::Failed);
    QCOMPARE(w.lastRun()->exitCode, 3);
    QVERIFY2(w.lastRun()->message.contains(QStringLiteral("driver compile")), qPrintable(w.lastRun()->message));
}

void TestControllers::warmupRefused()
{
    qputenv("FAKE_XSEMU_SCENARIO", "warmup_refuse");
    WarmupController w(*m_settings, *m_gate);
    QSignalSpy finished(&w, &WarmupController::finished);
    QVERIFY(w.start(false, {}));
    QVERIFY(finished.wait(10000));
    QCOMPARE(w.state(), WarmupController::State::Failed);
    QCOMPARE(w.lastRun()->exitCode, 3);
    QCOMPARE(w.lastRun()->message, QStringLiteral("another XSEmu process is running (XSEmu.exe 1234)"));
}

void TestControllers::gameRunPauseResumeStop()
{
    EmulatorController emu(*m_settings, *m_gate);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    QVERIFY(emu.checkLaunch(game).ok());
    QSignalSpy states(&emu, &EmulatorController::stateChanged);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QString error;
    QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
    QCOMPARE(emu.state(), EmulatorController::State::Booting);
    QCOMPARE(TitleConfig(Paths::xclToml(game.titleId())).value(QStringLiteral("device_type")).toString(), QStringLiteral("lockhart"));
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Running, 10000);
    QVERIFY(emu.hello().has_value());
    QCOMPARE(emu.hello()->proto, 1);
    QTRY_VERIFY_WITH_TIMEOUT(emu.stats().fps.has_value(), 5000);
    QVERIFY(emu.stats().ramFreeMb.has_value());

    emu.pause();
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Paused, 5000);
    QVERIFY(m_gate->ownerPaused());
    QTRY_VERIFY_WITH_TIMEOUT(emu.stats().heldBytes > 0, 5000);
    emu.resume();
    QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Running, 5000);
    // each protocol stats message is one sample; an overlay toggle is not a new one
    QVERIFY(emu.stats().sample > 0);
    const quint64 before = emu.stats().sample;
    emu.setOverlay(true);
    QCOMPARE(emu.stats().sample, before);
    QTRY_VERIFY_WITH_TIMEOUT(emu.stats().sample > before, 5000);
    emu.stop();
    QCOMPARE(emu.state(), EmulatorController::State::Stopping);
    QVERIFY(exited.wait(10000));
    const auto info = exited.first().first().value<EmulatorController::ExitInfo>();
    QCOMPARE(info.kind, EmulatorController::ExitInfo::Kind::Stopped);
    QVERIFY(info.sawExitLine);
    QVERIFY(!info.killed);
    QCOMPARE(emu.state(), EmulatorController::State::Idle);
    QVERIFY(m_gate->isFree());
    QVERIFY(m_settings->lastPlayed(game.titleId()).isValid());
}

// protocol v2: every value the Core reports changed lands in the game's settings file, and the next run
// starts with it (fake-xsemu's "settings" scenario reads --settings back into its values)
void TestControllers::coreSettingsAreKeptPerGame()
{
    qputenv("FAKE_XSEMU_SCENARIO", "settings");
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const Game other = fixtureGame(QStringLiteral("Coastline Drive"));
    const QString file = Paths::coreSettingsToml(game.titleId());
    QVERIFY(!QFileInfo::exists(file));
    EmulatorController emu(*m_settings, *m_gate);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QSignalSpy refused(&emu, &EmulatorController::coreSettingError);
    QString error;
    QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
    QTRY_COMPARE_WITH_TIMEOUT(emu.coreSettingsSchema().size(), 4, 10000);
    QCOMPARE(emu.hello()->proto, 2);
    QCOMPARE(emu.coreSettingsSchema().first().id, QStringLiteral("present.vsync"));
    QCOMPARE(emu.coreSettingValues().value(QStringLiteral("present.frame_cap")), QJsonValue(0));

    // the player turns vsync off in the overlay
    QTRY_COMPARE_WITH_TIMEOUT(TitleConfig(file).value(QStringLiteral("present.vsync")), QVariant(false), 10000);
    QCOMPARE(emu.coreSettingValues().value(QStringLiteral("present.vsync")), QJsonValue(false));
    // the launcher sets a frame cap past the range: the Core clamps it, and the clamped value is kept
    emu.setCoreSetting(QStringLiteral("present.frame_cap"), 500);
    QTRY_COMPARE_WITH_TIMEOUT(TitleConfig(file).value(QStringLiteral("present.frame_cap")), QVariant(qlonglong(360)), 5000);
    QCOMPARE(emu.coreSettingValues().value(QStringLiteral("present.frame_cap")), QJsonValue(360));
    emu.setCoreSetting(QStringLiteral("overlay.corner"), QStringLiteral("right"));
    QTRY_COMPARE_WITH_TIMEOUT(TitleConfig(file).value(QStringLiteral("overlay.corner")), QVariant(QStringLiteral("right")), 5000);
    // a setting the Core does not have is refused, and nothing is saved
    emu.setCoreSetting(QStringLiteral("present.nope"), 1);
    QVERIFY(refused.wait(5000));
    QCOMPARE(refused.first().at(0).toString(), QStringLiteral("present.nope"));
    QCOMPARE(refused.first().at(1).toString(), QStringLiteral("no setting is called present.nope"));
    QVERIFY(!TitleConfig(file).contains(QStringLiteral("present.nope")));
    QFile saved(file);
    QVERIFY(saved.open(QIODevice::ReadOnly));
    QCOMPARE(QString::fromUtf8(saved.readAll()),
             QStringLiteral("\"console.profile\" = \"series_s\"\n\"present.vsync\" = false\n\"present.frame_cap\" = 360\n\"overlay.corner\" = \"right\"\n"));
    QVERIFY(!QFileInfo::exists(Paths::coreSettingsToml(other.titleId())));
    emu.stop();
    QVERIFY(exited.wait(10000));

    // the next run passes the file with --settings, and the Core starts with what was saved
    QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
    QTRY_COMPARE_WITH_TIMEOUT(emu.coreSettingsSchema().size(), 4, 10000);
    const QJsonObject values = emu.coreSettingValues();
    QCOMPARE(values.value(QStringLiteral("present.vsync")), QJsonValue(false));
    QCOMPARE(values.value(QStringLiteral("present.frame_cap")), QJsonValue(360));
    QCOMPARE(values.value(QStringLiteral("overlay.corner")), QJsonValue(QStringLiteral("right")));
    emu.stop();
    QVERIFY(exited.wait(10000));
}

// The game's Console choice reaches the Core as console.profile in its settings file; a Series X
// picked in F3 becomes the game's Console choice, so the next launch starts as Series X again
void TestControllers::consoleChoiceAndF3AgreeOnTheCoresConsole()
{
    qputenv("FAKE_XSEMU_SCENARIO", "settings");
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const QString id = game.titleId();
    const QString file = Paths::coreSettingsToml(id);
    const QString profile = QLatin1String(LaunchConfig::kConsoleProfile);
    EmulatorController emu(*m_settings, *m_gate);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QString error;
    const auto run = [&](const char* device, const char* choice) {
        QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
        QTRY_COMPARE_WITH_TIMEOUT(emu.coreSettingsSchema().size(), 4, 10000);
        QCOMPARE(emu.hello()->deviceType, QLatin1String(device));
        QCOMPARE(emu.coreSettingValues().value(profile), QJsonValue(QLatin1String(choice)));
        QCOMPARE(TitleConfig(file).value(profile), QVariant(QLatin1String(choice)));
    };
    const auto stop = [&] {
        emu.stop();
        QVERIFY(exited.wait(10000));
    };

    // Game details: this game is a Series X
    m_settings->setGameOverride(id, QStringLiteral("device_type"), QStringLiteral("anaconda"));
    run("anaconda", "series_x");
    if (QTest::currentTestFailed())
        return;
    stop();
    if (QTest::currentTestFailed())
        return;

    // back to Series S on Game details while nothing runs: the next launch rewrites the file
    m_settings->setGameOverride(id, QStringLiteral("device_type"), QStringLiteral("lockhart"));
    run("lockhart", "series_s");
    if (QTest::currentTestFailed())
        return;
    // F3 picks Series X (a restart setting): saved in the file and in the game's Console choice
    emu.setCoreSetting(profile, QStringLiteral("series_x"));
    QTRY_COMPARE_WITH_TIMEOUT(TitleConfig(file).value(profile), QVariant(QStringLiteral("series_x")), 5000);
    QCOMPARE(m_settings->gameOverrides(id).value(QStringLiteral("device_type")).toString(), QStringLiteral("anaconda"));
    QCOMPARE(LaunchConfig::chosenDeviceType(*m_settings, id), QStringLiteral("anaconda"));
    stop();
    if (QTest::currentTestFailed())
        return;

    // the next launch keeps what F3 picked instead of reverting it
    run("anaconda", "series_x");
    if (QTest::currentTestFailed())
        return;
    stop();
    if (QTest::currentTestFailed())
        return;
}

// A hand-edited [console] table outvotes the line the launcher writes: the Core's hello names another
// console than the game's Console choice, and the run's log says where to look
void TestControllers::aConsoleTheCoreDidNotTakeIsLogged()
{
    qputenv("FAKE_XSEMU_SCENARIO", "settings");
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const QString file = Paths::coreSettingsToml(game.titleId());
    QVERIFY(QDir().mkpath(QFileInfo(file).absolutePath()));
    QFile f(file);
    QVERIFY(f.open(QIODevice::WriteOnly));
    f.write("[console]\nprofile = \"series_x\"\n");
    f.close();
    EmulatorController emu(*m_settings, *m_gate);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QSignalSpy logged(&emu, &EmulatorController::logLine);
    QString error;
    QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
    QTRY_VERIFY_WITH_TIMEOUT(emu.hello().has_value(), 10000);
    QCOMPARE(emu.hello()->deviceType, QStringLiteral("anaconda"));
    QCOMPARE(TitleConfig(file).value(QLatin1String(LaunchConfig::kConsoleProfile)), QVariant(QStringLiteral("series_s")));
    const auto mismatch = [&logged] {
        for (const QList<QVariant>& line : logged) {
            if (line.first().toString().startsWith(QLatin1String("XSEmu Core started as Series X, not the Series S")))
                return true;
        }
        return false;
    };
    QVERIFY(mismatch());
    emu.stop();
    QVERIFY(exited.wait(10000));
}

// fake-xsemu writes the XCL_* environment it was started with (FAKE_XSEMU_ENV_DUMP); the warm-up must
// see exactly what Play sees, or it fills a shader cache generation the game never reads
void TestControllers::playAndWarmupShareTheRunEnvironment()
{
    const QString dumps = m_dir->filePath(QStringLiteral("env"));
    QVERIFY(QDir().mkpath(dumps));
    qputenv("FAKE_XSEMU_ENV_DUMP", dumps.toUtf8());
    const auto cleanup = qScopeGuard([] { qunsetenv("FAKE_XSEMU_ENV_DUMP"); });
    const auto read = [&dumps](const QString& mode) {
        QFile f(QDir(dumps).filePath(mode + QStringLiteral(".env")));
        return f.open(QIODevice::ReadOnly) ? QString::fromUtf8(f.readAll()).split(QLatin1Char('\n')) : QStringList();
    };
    const auto runBoth = [&](const Game& game) {
        QFile::remove(QDir(dumps).filePath(QStringLiteral("warm-up.env")));
        QFile::remove(QDir(dumps).filePath(QStringLiteral("run.env")));
        WarmupController warmup(*m_settings, *m_gate);
        QSignalSpy finished(&warmup, &WarmupController::finished);
        QString error;
        QVERIFY2(warmup.start(false, game, &error), qPrintable(error));
        QVERIFY(finished.wait(20000));
        EmulatorController emu(*m_settings, *m_gate);
        QSignalSpy exited(&emu, &EmulatorController::exited);
        QVERIFY2(emu.start(game, 0, &error), qPrintable(error));
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Running, 10000);
        emu.stop();
        QVERIFY(exited.wait(10000));
    };

    const Game garden = fixtureGame(QStringLiteral("Signal Garden"));
    runBoth(garden);
    const QString defaults = LaunchConfig::profileIdentity(*m_settings, garden.titleId());
    QCOMPARE(m_settings->recentWarmups().first().profile, defaults);
    const QStringList played = read(QStringLiteral("run"));
    QCOMPARE(read(QStringLiteral("warm-up")), played);
    for (const QString& line : AppSettings::defaultRunProfile())
        QVERIFY2(played.contains(line), qPrintable(line));
    QVERIFY(played.contains(QStringLiteral("XCL_NETWORK=0")));

    // the game's own profile replaces the global one in both
    m_settings->setGameOverride(garden.titleId(), QStringLiteral("runProfile"), QStringList{QStringLiteral("XCL_LOOP_GUARD=4096")});
    QVERIFY(LaunchConfig::profileIdentity(*m_settings, garden.titleId()) != defaults);
    runBoth(garden);
    QCOMPARE(m_settings->recentWarmups().first().profile, LaunchConfig::profileIdentity(*m_settings, garden.titleId()));
    const QStringList own = read(QStringLiteral("run"));
    QCOMPARE(read(QStringLiteral("warm-up")), own);
    QVERIFY(own.contains(QStringLiteral("XCL_LOOP_GUARD=4096")));
    QVERIFY(!own.contains(QStringLiteral("XCL_SHADER_BACKEND=dxil")));
}

void TestControllers::gameCrash()
{
    qputenv("FAKE_XSEMU_SCENARIO", "crash");
    EmulatorController emu(*m_settings, *m_gate);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QVERIFY(emu.start(fixtureGame(QStringLiteral("Coastline Drive"))));
    QVERIFY(exited.wait(15000));
    const auto info = exited.first().first().value<EmulatorController::ExitInfo>();
    QCOMPARE(info.kind, EmulatorController::ExitInfo::Kind::Crash);
    QVERIFY(info.message.contains(QStringLiteral("ACCESS_VIOLATION")));
}

void TestControllers::gameFilesMissing()
{
    EmulatorController emu(*m_settings, *m_gate);
    const Game noExe = fixtureGame(QStringLiteral("Tide Pools"));
    const auto check = emu.checkLaunch(noExe);
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::GameFilesMissing);
    QVERIFY(check.reason.contains(QStringLiteral("TidePools.exe")));
    QVERIFY(!emu.start(noExe));

    qputenv("FAKE_XSEMU_SCENARIO", "files_missing");
    QSignalSpy exited(&emu, &EmulatorController::exited);
    QVERIFY(emu.start(fixtureGame(QStringLiteral("Signal Garden"))));
    QVERIFY(exited.wait(10000));
    const auto info = exited.first().first().value<EmulatorController::ExitInfo>();
    QCOMPARE(info.kind, EmulatorController::ExitInfo::Kind::Error);
    QCOMPARE(info.exitCode, 2);
    QVERIFY(info.message.contains(QStringLiteral("game files missing")));
}

void TestControllers::oneProcessAtATime()
{
    m_settings->setLaunchNeedMb(1 << 30);
    EmulatorController emu(*m_settings, *m_gate);
    const auto ram = emu.checkLaunch(fixtureGame(QStringLiteral("Signal Garden")));
    QVERIFY2(ram.problem == EmulatorController::LaunchCheck::Problem::NotEnoughRam,
             qPrintable(QStringLiteral("problem %1 need %2 free %3 setting %4: %5").arg(int(ram.problem)).arg(ram.needMb).arg(ram.freeMb).arg(m_settings->launchNeedMb()).arg(ram.reason)));
    QVERIFY(ram.needMb > ram.freeMb);
    m_settings->setLaunchNeedMb(0);

    WarmupController w(*m_settings, *m_gate);
    QVERIFY(emu.start(fixtureGame(QStringLiteral("Signal Garden"))));
    QString error;
    QVERIFY(!w.start(false, {}, &error));
    QVERIFY2(error.contains(QStringLiteral("Stop it to warm up")), qPrintable(error));
    QCOMPARE(emu.checkLaunch(fixtureGame(QStringLiteral("Coastline Drive"))).problem, EmulatorController::LaunchCheck::Problem::Busy);
    QSignalSpy exited(&emu, &EmulatorController::exited);
    m_gate->stopOwner();
    QVERIFY(exited.wait(10000));
    QVERIFY(m_gate->isFree());
    QVERIFY(w.checkStart().isEmpty());
}

void TestControllers::emulatorTooOldIsNeverStarted()
{
    QVERIFY(EmulatorBuild::speaksProtocol(QStringLiteral("XSEmu 0.9.0"), QStringLiteral("run [--control-pipe <name>] ... warm-up [--progress-json]")));
    QVERIFY(!EmulatorBuild::speaksProtocol(QStringLiteral("xcl 0.1.0"), QStringLiteral("--control-pipe --progress-json")));
    QVERIFY(!EmulatorBuild::speaksProtocol(QStringLiteral("XSEmu 0.8.0"), QStringLiteral("run <game folder>")));
    const EmulatorBuild fake = EmulatorBuild::probe(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH));
    QVERIFY2(fake.capable, qPrintable(fake.version));
#ifdef Q_OS_WIN
    QSKIP("the old emulator stand-in is a shell script");
#else
    // an older xcl: answers --version and --help, and would start the game for anything else
    const QString started = m_dir->filePath(QStringLiteral("started"));
    const QString old = m_dir->filePath(QStringLiteral("xcl.exe"));
    QFile script(old);
    QVERIFY(script.open(QIODevice::WriteOnly));
    script.write(QStringLiteral("#!/bin/sh\ncase \"$1\" in\n--version) echo 'xcl 0.1.0' ;;\n--help) echo 'usage: xcl run <game folder>' ;;\n*) touch '%1' ;;\nesac\n").arg(started).toUtf8());
    script.close();
    script.setPermissions(script.permissions() | QFileDevice::ExeOwner);
    const QByteArray saved = qgetenv("XSEMU_EMULATOR");
    qputenv("XSEMU_EMULATOR", old.toUtf8());

    const EmulatorBuild build = EmulatorBuild::probe(old);
    QVERIFY(build.found);
    QCOMPARE(build.version, QStringLiteral("xcl 0.1.0"));
    QVERIFY(!build.capable);
    EmulatorController emu(*m_settings, *m_gate);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    const auto check = emu.checkLaunch(game);
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::EmulatorTooOld);
    QVERIFY2(check.reason.contains(QStringLiteral("too old")), qPrintable(check.reason));
    QString error;
    QVERIFY(!emu.start(game, 0, &error));
    WarmupController w(*m_settings, *m_gate);
    QVERIFY2(w.checkStart(game).contains(QStringLiteral("too old")), qPrintable(w.checkStart(game)));
    QVERIFY(!w.start(false, game, &error));
    QTest::qWait(200);
    QVERIFY(!QFile::exists(started));
    QVERIFY(m_gate->isFree());
    qputenv("XSEMU_EMULATOR", saved);
#endif
}

// A runner that declares no shader pre-cache refuses a warm-up with that capability's own sentence,
// which is also what the disabled "Precaching unsupported" control shows; the words live in one place.
void TestControllers::aRunnerWithoutPrecacheSaysSo()
{
    const QString id = QStringLiteral("percyscarlett");
    const RunnerSpec* spec = Runners::find(id);
    QVERIFY(spec);
    QVERIFY2(!spec->supportsPrecache(), qPrintable(spec->id));
    installFakeRunner(id);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QCOMPARE(w.runnerFor(game)->id, id);
    QCOMPARE(w.checkStart(game), spec->precacheUnsupportedReason());
    QString error;
    QVERIFY(!w.start(false, game, &error));
    QCOMPARE(error, spec->precacheUnsupportedReason());
    QVERIFY(m_gate->isFree());
}

// The Windows 10 Direct3D 12 gate covers the warm-up too: a pre-cache runs the same program and would
// fail in its first pipeline compile, so it refuses with the launch refusal's own sentence.
void TestControllers::warmupRefusesWithoutTheRuntime()
{
    const QString id = QStringLiteral("victory-lite");
    const RunnerSpec* spec = Runners::find(id);
    QVERIFY(spec);
    QCOMPARE(spec->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
    installFakeRunner(id);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QVERIFY2(w.checkStart(game).isEmpty(), qPrintable(w.checkStart(game)));

    qputenv("XSEMU_WINDOWS_BUILD", "19045");
    const auto unset = qScopeGuard([] { qunsetenv("XSEMU_WINDOWS_BUILD"); });
    const QString why = w.checkStart(game);
    QVERIFY2(why.contains(QStringLiteral("Windows 10")) && why.contains(QStringLiteral("D3D12Core.dll")), qPrintable(why));
    QString error;
    QVERIFY(!w.start(false, game, &error));
    QCOMPARE(error, why);
    QVERIFY(m_gate->isFree());
}

// The refusal's sentence is the runtime problem plus one closing line; the problem's own hint already
// ends in a period, so the joined text must not show two.
void TestControllers::launchRefusalForTheMissingRuntimeReadsOnce()
{
    const QString id = QStringLiteral("mandy");
    const RunnerSpec* spec = Runners::find(id);
    QVERIFY(spec);
    installFakeRunner(id);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    EmulatorController emu(*m_settings, *m_gate);
    emu.setRunners(&runners);

    qputenv("XSEMU_WINDOWS_BUILD", "19045");
    const auto unset = qScopeGuard([] { qunsetenv("XSEMU_WINDOWS_BUILD"); });
    const auto check = emu.checkLaunch(game);
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::RunnerRuntimeMissing);
    QCOMPARE(check.reason, spec->runtimeProblem() + QStringLiteral(" Nothing was started."));
    QVERIFY2(!check.reason.contains(QStringLiteral("..")), qPrintable(check.reason));
    QString error;
    QVERIFY(!emu.start(game, 0, &error));
    QCOMPARE(error, check.reason);
    QVERIFY(m_gate->isFree());
}

// larp 2026.12.05 shipped an empty shader-replace folder: the catalog lists it in brokenVersions, so a
// copy at it is refused until it is updated, and the first run of the new version empties the cache
// folders clearOnVersionChange names (what the old version made) and nothing else.
void TestControllers::aBrokenVersionMustUpdateAndANewVersionEmptiesItsCaches()
{
    const QString id = QStringLiteral("larp");
    const RunnerSpec* spec = Runners::find(id);
    QVERIFY(spec);
    const QString broken = QStringLiteral("2026.12.05");
    QVERIFY(spec->isBrokenVersion(broken));
    QVERIFY(!spec->isBrokenVersion(spec->pinnedVersion()));
    installFakeRunner(id, broken);
    const QDir dir(spec->dataDir());
    const auto seed = [&dir](const QString& file) {
        QVERIFY(dir.mkpath(QFileInfo(dir.filePath(file)).path()));
        QFile f(dir.filePath(file));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write("made by an earlier version\n");
    };
    const QStringList cleared = {QStringLiteral("cache/shaders/0a/translation"), QStringLiteral("cache/pipelines/blobs/ab/blob")};
    const QStringList kept = {QStringLiteral("cache/dstorage/decoded"), QStringLiteral("cache/images/patched"), QStringLiteral("data/settings")};
    for (const QString& file : cleared + kept)
        seed(file);

    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    const RunnerManager::Status st = runners.status(id);
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QVERIFY(st.mustUpdate);
    QCOMPARE(st.updateVersion, spec->pinnedVersion());
    QVERIFY(runners.isRunnable(id));
    EmulatorController emu(*m_settings, *m_gate);
    emu.setRunners(&runners);
    const auto check = emu.checkLaunch(game);
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::RunnerMustUpdate);
    QVERIFY2(check.reason.contains(broken) && check.reason.contains(spec->pinnedVersion()), qPrintable(check.reason));
    QString error;
    QVERIFY(!emu.start(game, 0, &error));
    QCOMPARE(error, check.reason);
    QVERIFY(m_gate->isFree());
    WarmupController w(*m_settings, *m_gate);
    w.setRunners(&runners);
    QCOMPARE(w.checkStart(game), check.reason);
    for (const QString& file : cleared + kept)
        QVERIFY2(QFileInfo::exists(dir.filePath(file)), qPrintable(file)); // nothing is touched by a refusal

    const auto play = [&] {
        QSignalSpy exited(&emu, &EmulatorController::exited);
        QString why;
        QVERIFY2(emu.start(game, 0, &why), qPrintable(why));
        QVERIFY(!exited.wait(1500));
        QVERIFY(emu.isActive());
        emu.stop();
        QTRY_COMPARE_WITH_TIMEOUT(emu.state(), EmulatorController::State::Idle, 15000);
    };
    installFakeRunner(id); // updated to the pin
    QVERIFY(!runners.status(id).mustUpdate);
    QVERIFY(emu.checkLaunch(game).ok());
    play();
    for (const QString& file : cleared)
        QVERIFY2(!QFileInfo::exists(dir.filePath(file)), qPrintable(file));
    QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("cache/shaders"))));
    QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("cache/pipelines"))));
    for (const QString& file : kept)
        QVERIFY2(QFileInfo::exists(dir.filePath(file)), qPrintable(file));
    QFile marker(dir.filePath(QStringLiteral("caches-version")));
    QVERIFY(marker.open(QIODevice::ReadOnly));
    QCOMPARE(QString::fromUtf8(marker.readAll()).trimmed(), spec->pinnedVersion());
    marker.close();

    // the next run of the same version keeps what the first one made
    for (const QString& file : cleared)
        seed(file);
    play();
    for (const QString& file : cleared)
        QVERIFY2(QFileInfo::exists(dir.filePath(file)), qPrintable(file));
}

void TestControllers::nvidiaRunnerPrecachesRecordedPipelines()
{
    const QByteArray oldBuild = qgetenv("XSEMU_WINDOWS_BUILD");
    const auto restore = qScopeGuard([&] {
        if (oldBuild.isEmpty())
            qunsetenv("XSEMU_WINDOWS_BUILD");
        else
            qputenv("XSEMU_WINDOWS_BUILD", oldBuild);
    });
    qputenv("XSEMU_WINDOWS_BUILD", "22000");
    const QString id = QStringLiteral("victory-nvidia");
    installFakeRunner(id);
    const RunnerSpec* spec = Runners::find(id);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    m_settings->setGameOverride(game.titleId(), QStringLiteral("runner"), id);
    RunnerManager runners;
    WarmupController warmup(*m_settings, *m_gate);
    warmup.setRunners(&runners);
    QString error;
    QSignalSpy finished(&warmup, &WarmupController::finished);
    QVERIFY2(warmup.start(false, game, &error), qPrintable(error));
    QCOMPARE(finished.count(), 1);
    QVERIFY(warmup.lastRun().has_value());
    QVERIFY(warmup.lastRun()->result == WarmupRun::Result::NothingToBuild);
    QVERIFY(warmup.lastRun()->message.startsWith(QStringLiteral("Play once")));

    const QString book = QDir(spec->resolvedCacheDir()).filePath(QStringLiteral("pipelines/known-pipelines.bin"));
    QVERIFY(QDir().mkpath(QFileInfo(book).absolutePath()));
    QFile file(book);
    QVERIFY(file.open(QIODevice::WriteOnly));
    QCOMPARE(file.write(QByteArray(1996, '\n')), 1996);
    file.close();

    const WarmupRun run = precache(id, game);
    QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
    QCOMPARE(run.done, 1996);
    QCOMPARE(run.total, 1996);
    const auto tokens = spec->tokens(game.folder, QDir(game.folder).filePath(game.exe), game.titleId(), QStringLiteral("lockhart"), 0);
    const auto env = spec->processEnvironment(tokens, {});
    QCOMPARE(env.value(QStringLiteral("VICTORY_PIPELINE_BOOK")), QStringLiteral("1"));
    QCOMPARE(env.value(QStringLiteral("VICTORY_HOST_WAVE")), QStringLiteral("32"));
    QCOMPARE(QDir::fromNativeSeparators(env.value(QStringLiteral("VICTORY_HOME"))), spec->dataDir());
}

void TestControllers::busyMarkerBlocksPlayAndWarmup()
{
    const QString marker = m_dir->filePath(QStringLiteral("game-pending"));
    m_settings->setBusyMarker(marker);
#ifdef XSEMU_DEV_BUSY_MARKER
    QCOMPARE(m_settings->busyMarker(), marker);
    qputenv("XSEMU_BUSY_MARKER", "/elsewhere/marker");
    QCOMPARE(m_settings->busyMarker(), QStringLiteral("/elsewhere/marker"));
#else
    QVERIFY(m_settings->busyMarker().isEmpty());
    qputenv("XSEMU_BUSY_MARKER", marker.toUtf8());
    QVERIFY(m_settings->busyMarker().isEmpty());
#endif
    qunsetenv("XSEMU_BUSY_MARKER");
    m_gate->setBusyMarker(m_settings->busyMarker());

    EmulatorController emu(*m_settings, *m_gate);
    WarmupController w(*m_settings, *m_gate);
    const Game game = fixtureGame(QStringLiteral("Signal Garden"));
    QVERIFY(emu.checkLaunch(game).ok());
#ifdef XSEMU_DEV_BUSY_MARKER
    QSignalSpy changed(m_gate.get(), &ProcessGate::changed);
#endif
    QFile f(marker);
    QVERIFY(f.open(QIODevice::WriteOnly));
    f.close();
#ifdef XSEMU_DEV_BUSY_MARKER
    QVERIFY(changed.wait(3000));
    const auto check = emu.checkLaunch(game);
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::OtherEmulatorRunning);
    QCOMPARE(check.marker, marker);
    QVERIFY2(check.reason.startsWith(QStringLiteral("Emulator busy")), qPrintable(check.reason));
    QVERIFY(w.checkStart(game).startsWith(QStringLiteral("Emulator busy")));
    QString error;
    QVERIFY(!emu.start(game, 0, &error));
    QVERIFY(!w.start(false, game, &error));
    QVERIFY(m_gate->isFree());
    QVERIFY(QFile::remove(marker));
    QVERIFY(changed.wait(3000));
#else
    m_gate->setBusyMarker(marker);
    QVERIFY(m_gate->busyMarker().isEmpty());
    QVERIFY(ProcessGate::externalFor(marker).marker.isEmpty());
#endif
    QVERIFY(emu.checkLaunch(game).ok());
    QVERIFY(w.checkStart(game).isEmpty());
}

void TestControllers::runningEmulatorProcessBlocks()
{
#ifdef Q_OS_WIN
    QSKIP("needs a long-running stand-in named xcl.exe");
#else
    const QString sleep = QStandardPaths::findExecutable(QStringLiteral("sleep"));
    if (sleep.isEmpty())
        QSKIP("no sleep binary");
    const QString xcl = m_dir->filePath(QStringLiteral("xcl.exe"));
    QVERIFY(QFile::copy(sleep, xcl));
    QSignalSpy changed(m_gate.get(), &ProcessGate::changed);
    QProcess p;
    p.start(xcl, {QStringLiteral("30")});
    QVERIFY(p.waitForStarted());
    EmulatorController emu(*m_settings, *m_gate);
    const auto check = emu.checkLaunch(fixtureGame(QStringLiteral("Signal Garden")));
    QCOMPARE(check.problem, EmulatorController::LaunchCheck::Problem::OtherEmulatorRunning);
    QVERIFY2(check.processes.contains(QStringLiteral("xcl.exe %1").arg(p.processId())), qPrintable(check.processes.join(QLatin1Char(','))));
    QVERIFY(changed.wait(3000));
    p.kill();
    p.waitForFinished();
    QVERIFY(emu.checkLaunch(fixtureGame(QStringLiteral("Signal Garden"))).ok());
#endif
}

QTEST_GUILESS_MAIN(TestControllers)
void TestControllers::probeChildIsNotAnotherEmulator()
{
    // The launcher's own XSEmu.exe --version child matches the names of another emulator; while it
    // answers, the gate stays free. The copies sit beside the fake so they find the same libraries.
    const QDir fakeDir = QFileInfo(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH)).dir();
    const QString exe = fakeDir.filePath(QStringLiteral("XSEmu.exe"));
    const QString abandoned = fakeDir.filePath(QStringLiteral("XSEmu-abandoned.exe"));
    for (const QString& copy : {exe, abandoned}) {
        QFile::remove(copy);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_EMULATOR_PATH), copy));
    }
    const auto removeCopies = qScopeGuard([exe, abandoned] {
        QFile::remove(exe);
        QFile::remove(abandoned);
    });
    qputenv("FAKE_XSEMU_VERSION_DELAY_MS", "1500");
    const auto unset = qScopeGuard([] { qunsetenv("FAKE_XSEMU_VERSION_DELAY_MS"); });

    QElapsedTimer clock;
    clock.start();
    std::future<EmulatorBuild> probe = std::async(std::launch::async, [exe] { return EmulatorBuild::probe(exe); });
    const auto answering = [&probe] { return probe.wait_for(std::chrono::seconds(0)) != std::future_status::ready; };
    QSignalSpy changed(m_gate.get(), &ProcessGate::changed);
    QTest::qWait(500);
    QVERIFY2(answering(), "the --version child should still be answering");
    QStringList seen;
    while (answering()) {
        seen << m_gate->external().processes;
        QTest::qWait(100);
    }
    const EmulatorBuild answer = probe.get();
    QVERIFY2(seen.isEmpty(), qPrintable(seen.join(QLatin1Char(','))));
    QVERIFY(clock.elapsed() >= 1500);
    QVERIFY2(answer.capable, qPrintable(answer.version));
    QCOMPARE(changed.count(), 0);
    QVERIFY(m_gate->isFree());

    // a launch starting while it asks abandons the question; nothing is kept, so it is asked again later
    std::atomic<bool> launched = false;
    clock.restart();
    probe = std::async(std::launch::async, [abandoned, &launched] { return EmulatorBuild::probe(abandoned, [&launched] { return launched.load(); }); });
    QTest::qWait(300);
    launched = true;
    const EmulatorBuild cut = probe.get();
    QVERIFY2(clock.elapsed() < 1200, qPrintable(QString::number(clock.elapsed())));
    QVERIFY(!cut.found);
    QVERIFY(!EmulatorBuild::cached(abandoned).found);
}

#include "tst_controllers.moc"
