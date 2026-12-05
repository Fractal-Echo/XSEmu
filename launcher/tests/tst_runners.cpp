// Runners: the curated list, the recommendation, progress parsing, and real installs (a release
// asset over file:// with its SHA-256, and a source build from a local Git repository).
#include "AppSettings.h"
#include "DiskSpace.h"
#include "EmulatorController.h"
#include "Game.h"
#include "Paths.h"
#include "ProcessGate.h"
#include "ProgressParsers.h"
#include "Runner.h"
#include "RunnerInstall.h"
#include "RunnerManager.h"
#include "RunnerUpdate.h"

#include <algorithm>

#include <QCryptographicHash>
#include <QDateTime>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QProcess>
#include <QRegularExpression>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QStandardPaths>
#include <QTcpServer>
#include <QTcpSocket>
#include <QTemporaryDir>
#include <QTest>
#include <QTimeZone>
#include <QUrl>

#include <tuple>

namespace {

constexpr quint64 kGb = 1024ULL * 1024 * 1024;

bool run(const QString& program, const QStringList& args, const QString& dir)
{
    QProcess p;
    p.setWorkingDirectory(dir);
    p.start(program, args);
    return p.waitForFinished(30000) && p.exitStatus() == QProcess::NormalExit && p.exitCode() == 0;
}

QString sha256(const QString& path)
{
    QFile f(path);
    QCryptographicHash h(QCryptographicHash::Sha256);
    f.open(QIODevice::ReadOnly);
    h.addData(&f);
    return QString::fromLatin1(h.result().toHex());
}

}

class TestRunners : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void curatedList();
    void precacheCapability();
    void percyScarlett();
    void larpLaunchesAsItsRelease();
    void mandyAndVictoryLite();
    void foxhound();
    void whiplash();
    void whiplashSettings();
    void victoryRunnersDisableOwnPreload();
    void runnerRuntimeOnWindows10();
    void meshShaderFamilies();
    void portWatchLaunchContracts();
    void xvalkyrieSettingsReachItsRuns();
    void openScarlettSettingsReachItsRuns();
    void darnerReplacesVictoryNvidia();
    void aRunnerOnAForgeIsFetchedFromIt();
    void darnerCarriesVictoryNvidiaSettings();
    void sandbarRunner();
    void optionAndSettingVariablesAreNeverInherited();
    void sandbarSettingsReachItsRuns();
    void darnerSettingsReachItsRuns();
    void sandbarUploadHeapDetection();
    void sandbarRecommendation();
    void sandbarInstallsFromItsZip();
    void defaultRunnerFallsBackToARunner();
    void recommendation();
    void parsers_data();
    void parsers();
    void installsReleaseAsset();
    void installsStandaloneExecutable();
    void reinstallKeepsPlacedRuntime();
    void copyPlacedRuntimeCoversARebuildElsewhere();
    void ensurePlacedRuntimeRestoresFromRollbackCopy();
#ifdef Q_OS_LINUX
    void rejectsDownloadWriteFailure();
#endif
    void cancellingLeavesNoFailure();
    void aFailedDownloadIsRetried();
    void aDownloadFallsBackToEachMirrorAndRecordsWhoServedIt();
    void aRefusedDownloadIsNotRetriedButAFailingServerIs();
    void rejectsWrongHash();
    void buildsFromSource();
    void buildsFromSourceArchive();
    void refusesSourceArchiveWithWrongHash();
    void stepProgramsUseTheStepsPath();
    void locationPersistsAcrossRestarts();
    void moveKeepsTheInstall();
    void moveCopiesAcrossDrives();
    void rebuildThere();
    void closingDuringARebuildKeepsTheOldLocation();
    void closingAfterTheSettingsAreGoneHasNothingToRollBack();
    void refusesWhileBusy();
    void runnersFolderKeepsInstalledRunners();
    void freeSpaceWarning();
    void uninstallDeletesOffTheUiThread();
    void uninstallRefusedWhileInUse();
    void fetchFallsBackAndChecksIds();

private:
    void ensureBuilt(RunnerManager& m, const QString& id);
    void resetLocations();

    // a copy of a curated archive runner pointed at m_sourceZip, built with cmake -E copy
    RunnerSpec archiveRunner(const QString& id, const QString& sha256) const;

    QTemporaryDir m_dir;
    QString m_zip;
    QString m_sourceZip; // a source archive: README at its root, no top-level folder
    bool m_haveGit = false;
    QString m_commit;
    QString m_tree;
};

void TestRunners::initTestCase()
{
    qputenv("XSEMU_RUNNERS_DIR", m_dir.filePath(QStringLiteral("runners")).toUtf8());

    // a release asset: one top-level folder holding the program and a file the spec copies
    const QString pkg = m_dir.filePath(QStringLiteral("pkg/fake-1.0"));
    QVERIFY(QDir().mkpath(pkg + QStringLiteral("/native")));
    for (const QString& name : {QStringLiteral("native/engine"), QStringLiteral("runtime.dll")}) {
        QFile f(QDir(pkg).filePath(name));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write(name.toUtf8());
    }
    m_zip = m_dir.filePath(QStringLiteral("fake-1.0.zip"));
#ifdef Q_OS_WIN
    QVERIFY(run(QStringLiteral("tar"), {QStringLiteral("-a"), QStringLiteral("-c"), QStringLiteral("-f"), m_zip, QStringLiteral("fake-1.0")}, m_dir.filePath(QStringLiteral("pkg"))));
#else
    if (!QStandardPaths::findExecutable(QStringLiteral("unzip")).isEmpty())
        QVERIFY(run(QStringLiteral("python3"), {QStringLiteral("-c"), QStringLiteral("import shutil,sys; shutil.make_archive(sys.argv[1][:-4], 'zip', sys.argv[2], 'fake-1.0')"), m_zip, m_dir.filePath(QStringLiteral("pkg"))}, m_dir.path()));
#endif

    // a source archive as the Whiplash mirror publishes one: the tree's files at the top
    const QString archiveTree = m_dir.filePath(QStringLiteral("archive-src"));
    QVERIFY(QDir().mkpath(archiveTree));
    {
        QFile f(QDir(archiveTree).filePath(QStringLiteral("README")));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write("runner source from an archive\n");
        f.flush();
        QVERIFY(f.setFileTime(QDateTime(QDate(2020, 1, 1), QTime(0, 0), QTimeZone::utc()), QFileDevice::FileModificationTime));
    }
    m_sourceZip = m_dir.filePath(QStringLiteral("whiplash-amd-source.zip"));
#ifdef Q_OS_WIN
    QVERIFY(run(QStringLiteral("tar"), {QStringLiteral("-a"), QStringLiteral("-c"), QStringLiteral("-f"), m_sourceZip, QStringLiteral("README")}, archiveTree));
#else
    if (!QStandardPaths::findExecutable(QStringLiteral("unzip")).isEmpty())
        QVERIFY(run(QStringLiteral("python3"), {QStringLiteral("-c"), QStringLiteral("import shutil,sys; shutil.make_archive(sys.argv[1][:-4], 'zip', sys.argv[2])"), m_sourceZip, archiveTree}, m_dir.path()));
#endif

    // a source repository with one commit
    const QString repo = m_dir.filePath(QStringLiteral("repo"));
    m_haveGit = !QStandardPaths::findExecutable(QStringLiteral("git")).isEmpty();
    if (m_haveGit) {
        QDir().mkpath(repo);
        QFile f(QDir(repo).filePath(QStringLiteral("README")));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write("runner source\n");
        f.close();
        const QStringList id = {QStringLiteral("-c"), QStringLiteral("user.name=t"), QStringLiteral("-c"), QStringLiteral("user.email=t@t")};
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("init"), QStringLiteral("-q")}, repo));
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("add"), QStringLiteral("README")}, repo));
        QVERIFY(run(QStringLiteral("git"), id + QStringList{QStringLiteral("commit"), QStringLiteral("-q"), QStringLiteral("-m"), QStringLiteral("one")}, repo));
        QProcess p;
        p.setWorkingDirectory(repo);
        p.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD")});
        QVERIFY(p.waitForFinished());
        m_commit = QString::fromLatin1(p.readAllStandardOutput()).trimmed();
        // allow fetching an unadvertised commit by SHA from this repository
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("config"), QStringLiteral("uploadpack.allowReachableSHA1InWant"), QStringLiteral("true")}, repo));
        QProcess tree;
        tree.setWorkingDirectory(repo);
        tree.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD^{tree}")});
        QVERIFY(tree.waitForFinished());
        m_tree = QString::fromLatin1(tree.readAllStandardOutput()).trimmed();

        // cool_fox's three sources: one gone, one a different commit (another fork's tip), one the pin
        const QString other = m_dir.filePath(QStringLiteral("other"));
        QDir().mkpath(other);
        QFile o(QDir(other).filePath(QStringLiteral("README")));
        QVERIFY(o.open(QIODevice::WriteOnly));
        o.write("a later fork\n");
        o.close();
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("-c"), QStringLiteral("init.defaultBranch=main"), QStringLiteral("init"), QStringLiteral("-q")}, other));
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("add"), QStringLiteral("README")}, other));
        QVERIFY(run(QStringLiteral("git"), id + QStringList{QStringLiteral("commit"), QStringLiteral("-q"), QStringLiteral("-m"), QStringLiteral("fork")}, other));
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("clone"), QStringLiteral("-q"), QStringLiteral("--bare"), other, m_dir.filePath(QStringLiteral("remote-fork.git"))}, m_dir.path()));
        QVERIFY(run(QStringLiteral("git"), {QStringLiteral("clone"), QStringLiteral("-q"), QStringLiteral("--bare"), repo, m_dir.filePath(QStringLiteral("remote-pin.git"))}, m_dir.path()));
    }

    // re-pin two runners at the local asset and repository before the list is first read
    // (append, not QJsonArray{QJsonArray{...}}: MSVC takes that as a copy of the inner array)
    QJsonArray buildSteps;
    buildSteps.append(QJsonArray{QStringLiteral("git"), QStringLiteral("archive"), QStringLiteral("-o"), QStringLiteral("{targetDir}/runner.tar"), QStringLiteral("HEAD")});
    QJsonObject feed;
    feed.insert(QStringLiteral("kelvaroq"), QJsonObject{{QStringLiteral("tag"), QStringLiteral("v1.0")},
                                                         {QStringLiteral("asset"), QStringLiteral("fake-1.0.zip")},
                                                         {QStringLiteral("sha256"), QFileInfo::exists(m_zip) ? sha256(m_zip) : QString(64, QLatin1Char('0'))},
                                                         {QStringLiteral("url"), QUrl::fromLocalFile(m_zip).toString()},
                                                         {QStringLiteral("executable"), QStringLiteral("native/engine")}});
    feed.insert(QStringLiteral("victory-7900xtx"), QJsonObject{{QStringLiteral("tag"), QStringLiteral("v1.0")},
                                                                {QStringLiteral("asset"), QStringLiteral("fake-1.0.zip")},
                                                                {QStringLiteral("sha256"), QString(64, QLatin1Char('a'))},
                                                                {QStringLiteral("url"), QUrl::fromLocalFile(m_zip).toString()},
                                                                {QStringLiteral("executable"), QStringLiteral("native/engine")}});
    feed.insert(QStringLiteral("percyscarlett"), QJsonObject{{QStringLiteral("keep"), true}});
    for (const char* id : {"sandbar", "darner", "victory-nvidia", "xvalkyrie", "openscarlett", "mandy", "victory-lite", "foxhound", "whiplash-amd", "whiplash-nvidia", "larp"})
        feed.insert(QLatin1String(id), QJsonObject{{QStringLiteral("keep"), true}});
    feed.insert(QStringLiteral("victory-dexnom"), QJsonObject{{QStringLiteral("commit"), m_commit.isEmpty() ? QString(40, QLatin1Char('0')) : m_commit},
                                                               {QStringLiteral("repo"), QUrl::fromLocalFile(repo).toString()},
                                                               {QStringLiteral("buildSteps"), buildSteps},
                                                               {QStringLiteral("artifacts"), QJsonObject{{QStringLiteral("runner.tar"), QStringLiteral("runner.tar")}}},
                                                               {QStringLiteral("executable"), QStringLiteral("runner.tar")}});
    feed.insert(QStringLiteral("coolfox"), QJsonObject{{QStringLiteral("commit"), m_commit.isEmpty() ? QString(40, QLatin1Char('0')) : m_commit},
                                                        {QStringLiteral("tree"), m_tree},
                                                        {QStringLiteral("remotes"), QJsonArray{QUrl::fromLocalFile(m_dir.filePath(QStringLiteral("remote-gone.git"))).toString(),
                                                                                               QUrl::fromLocalFile(m_dir.filePath(QStringLiteral("remote-fork.git"))).toString(),
                                                                                               QUrl::fromLocalFile(m_dir.filePath(QStringLiteral("remote-pin.git"))).toString()}},
                                                        {QStringLiteral("buildSteps"), buildSteps},
                                                        {QStringLiteral("artifacts"), QJsonObject{{QStringLiteral("runner.tar"), QStringLiteral("runner.tar")}}},
                                                        {QStringLiteral("executable"), QStringLiteral("runner.tar")}});
    const QString feedPath = m_dir.filePath(QStringLiteral("feed.json"));
    QFile f(feedPath);
    QVERIFY(f.open(QIODevice::WriteOnly));
    f.write(QJsonDocument(feed).toJson());
    f.close();
    qputenv("XSEMU_RUNNER_FEED", feedPath.toUtf8());
}

// A repository on a Gitea or Forgejo forge: its page, clone URL and release downloads are on that
// forge, at the paths GitHub uses; with no forge they are GitHub's.
void TestRunners::aRunnerOnAForgeIsFetchedFromIt()
{
    RunnerSpec r;
    r.repo = QStringLiteral("github/owner--fork");
    r.forge = QStringLiteral("https://forge.example.org/");
    r.install = RunnerSpec::Install::ReleaseAsset;
    r.releaseTag = QStringLiteral("v1.2");
    r.assetName = QStringLiteral("fork-1.2-win64.zip");
    QCOMPARE(r.repoUrl(), QStringLiteral("https://forge.example.org/github/owner--fork"));
    QCOMPARE(r.forgeName(), QStringLiteral("forge.example.org"));
    QCOMPARE(r.sourceLabel(), QStringLiteral("forge.example.org/github/owner--fork"));
    QCOMPARE(r.cloneUrl(), QStringLiteral("https://forge.example.org/github/owner--fork.git"));
    QCOMPARE(r.fetchUrls(), QStringList{r.cloneUrl()});
    QCOMPARE(r.downloadUrl(), QStringLiteral("https://forge.example.org/github/owner--fork/releases/download/v1.2/fork-1.2-win64.zip"));

    r.forge.clear();
    r.repo = QStringLiteral("owner/fork");
    QCOMPARE(r.forgeName(), QStringLiteral("GitHub"));
    QCOMPARE(r.sourceLabel(), QStringLiteral("github.com/owner/fork"));
    QCOMPARE(r.cloneUrl(), QStringLiteral("https://github.com/owner/fork.git"));
    QCOMPARE(r.downloadUrl(), QStringLiteral("https://github.com/owner/fork/releases/download/v1.2/fork-1.2-win64.zip"));
}

void TestRunners::curatedList()
{
    const QList<RunnerSpec>& list = Runners::curated();
    QCOMPARE(list.size(), 16);
    // runners only: no Core ships with the launcher, and the protocol Core is in the list only while
    // XSEMU_EMULATOR names a program (this test sets none)
    QVERIFY(!Runners::find(QStringLiteral("xsemu")));
    QVERIFY(!Runners::find(QStringLiteral("xsemu-core")));
    for (const RunnerSpec& r : list) {
        QVERIFY2(!r.shipsWithLauncher() && !r.speaksCoreProtocol(), qPrintable(r.id));
        QVERIFY2(Runners::find(r.id) == &r, qPrintable(r.id));
        QVERIFY2(r.isPinned() || r.shipsWithLauncher(), qPrintable(r.id)); // the feed re-pins the Windows-only ones here
        if (!r.speaksCoreProtocol()) {
            QVERIFY(!r.canPause && !r.canOverlay);
            QCOMPARE(r.embed, RunnerSpec::Embed::Docked);
        }
    }
    // two forks take one console: VIctory (DexNom) has no Series S mode, and VIctory-LITE's own 4 GB
    // launcher always starts a Series S, so games that use either run as that console
    for (const RunnerSpec& r : list) {
        if (r.id == QLatin1String("victory-dexnom"))
            QCOMPARE(r.consoleOnly, QStringLiteral("anaconda"));
        else if (r.id == QLatin1String("victory-lite"))
            QCOMPARE(r.consoleOnly, QStringLiteral("lockhart"));
        else
            QVERIFY2(r.consoleOnly.isEmpty(), qPrintable(r.id));
    }
    QVERIFY(Runners::find(QStringLiteral("victory-dexnom"))->pinsConsole());
    QVERIFY(Runners::find(QStringLiteral("victory-lite"))->pinsConsole());

    const RunnerSpec* k = Runners::find(QStringLiteral("kelvaroq"));
    QCOMPARE(k->precache.size(), 2);
    QVERIFY(k->precache.first().check);
    QCOMPARE(k->precache.last().cancel, RunnerSpec::PrecacheCancel::CloseStdin);
    QCOMPARE(k->stop, RunnerSpec::Stop::SysCommandClose);
    QVERIFY(!k->note.isEmpty());

    const QStringList args = RunnerSpec::expand(k->launchArgs, k->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("lockhart"), 0));
    QCOMPARE(args, (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(QStringLiteral("/g/Game.exe")), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")}));
    QCOMPARE(QDir::fromNativeSeparators(k->resolvedCacheDir()), QDir(Paths::runnerDir(QStringLiteral("kelvaroq"))).filePath(QStringLiteral("cache")));
    QCOMPARE(RunnerSpec::expand(QStringLiteral("{console} {unknown}"), k->tokens({}, {}, {}, QStringLiteral("anaconda"), 0)), QStringLiteral("series-x {unknown}"));

    // cool_fox: always a Series S, whatever the game's console (its environment: tst_controllers)
    const RunnerSpec* f = Runners::find(QStringLiteral("coolfox"));
    QVERIFY(f);
    QCOMPARE(f->name, QStringLiteral("cool_fox (codec_d)"));
    QCOMPARE(f->badge, QStringLiteral("NVIDIA \u00B7 tuned on RTX 5090 (32 GB RAM)"));
    const auto tokens = f->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QCOMPARE(RunnerSpec::expand(f->launchArgs, tokens),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(QStringLiteral("/g/Game.exe")), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")}));
    QCOMPARE(f->precache.size(), 2);
    QCOMPARE(RunnerSpec::expand(f->precache.first().args, tokens).mid(0, 2), (QStringList{QStringLiteral("shaders"), QStringLiteral("--jobs")}));
    QCOMPARE(RunnerSpec::expand(f->precache.last().args, tokens).mid(0, 2), (QStringList{QStringLiteral("warm"), QStringLiteral("--used")}));
    QCOMPARE(f->precache.last().needs, QStringList{QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")});
}

// The pre-cache is a declared capability, not a name: a spec with no steps has none, and everything
// that offers or refuses a pre-cache reads these two answers rather than the runner's id.
void TestRunners::precacheCapability()
{
    const RunnerSpec* k = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(k);
    QVERIFY(k->supportsPrecache());
    QVERIFY(k->precacheUnsupportedReason().contains(QStringLiteral("no shader pre-cache")));

    RunnerSpec port; // a port that builds its shaders while the game runs, as the list would declare it
    port.install = RunnerSpec::Install::ReleaseAsset;
    port.id = QStringLiteral("example-port");
    port.name = QStringLiteral("Example Port");
    QVERIFY(port.precache.isEmpty());
    QVERIFY(!port.supportsPrecache());
    QCOMPARE(port.precacheUnsupportedReason(),
             QStringLiteral("Example Port has no shader pre-cache; it builds what it needs while the game runs."));
}

// PercyScarlett: the zip wraps one folder, the exe sits in it, the launch line is its play.bat's,
// and it declares no pre-cache, so the launcher must treat it as "precaching unsupported".
void TestRunners::percyScarlett()
{
    const RunnerSpec* p = Runners::find(QStringLiteral("percyscarlett"));
    QVERIFY(p);
    QCOMPARE(p->repo, QStringLiteral("rpatty-dev/PercyScarlett"));
    QCOMPARE(p->licence, QStringLiteral("GPL-3.0"));
    QCOMPARE(p->releaseTag, QStringLiteral("v1.0.0"));
    QCOMPARE(p->assetName, QStringLiteral("PercyScarlett_v1.0.0_runtime_Win64.zip"));
    QCOMPARE(p->assetSha256, QStringLiteral("776770c03bed58b58141b59f97dc6062b6e252804eca91454871996a97531fad"));
    QCOMPARE(p->executable, QStringLiteral("victory.exe"));
    QVERIFY(p->isPinned()); // the feed stands it in on any OS, as it does for the other Windows-only runners
    QVERIFY(!p->supportsPrecache());
    // a folder with a drive on Windows: {gameExeDir} is absolutePath(gameExe), and a path rooted at
    // "/" alone means "the root of the current drive" there, which the assertion would then miss
#ifdef Q_OS_WIN
    const QString gameDir = QStringLiteral("C:/Games/g");
#else
    const QString gameDir = QStringLiteral("/g");
#endif
    const QString gameExe = gameDir + QStringLiteral("/Game.exe");
    const auto tokens = p->tokens(gameDir, gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QCOMPARE(RunnerSpec::expand(p->launchArgs, tokens),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(gameExe), QStringLiteral("--execute"), QStringLiteral("--console"),
                          QStringLiteral("series-s")}));
    // every data folder it writes goes into the runner's own directory, so moving the runner moves them
    QStringList env;
    for (const auto& [key, value] : p->environment)
        env << key + QLatin1Char('=') + QDir::fromNativeSeparators(RunnerSpec::expand(value, tokens));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_GAME_DIR=") + gameDir), qPrintable(env.join(QLatin1Char(' '))));
    const QString runnerDir = QDir::fromNativeSeparators(Paths::runnerDir(p->id));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_CACHE_DIR=") + runnerDir + QStringLiteral("/cache")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_DATA_DIR=") + runnerDir + QStringLiteral("/data")), qPrintable(env.join(QLatin1Char(' '))));

    // texture levels on demand is a switch, on by default as its play.bat sets it, and the texture
    // cap a per-game choice; both are variables its run reads, never arguments
    QCOMPARE(p->options.size(), 1);
    QCOMPARE(p->options.first().key, QStringLiteral("levelsOnDemand"));
    QVERIFY(p->options.first().on);
    QCOMPARE(p->settings.size(), 1);
    const RunnerSpec::Setting& budget = p->settings.first();
    QCOMPARE(budget.key, QStringLiteral("textureBudget"));
    QCOMPARE(budget.values.first(), QString());
    QCOMPARE(budget.labels.size(), budget.values.size());
    const QProcessEnvironment defaults = p->processEnvironment(tokens, {}, false);
    QCOMPARE(defaults.value(QStringLiteral("VICTORY_LEVELS_ON_DEMAND")), QStringLiteral("1"));
    QVERIFY(!defaults.contains(QStringLiteral("VICTORY_TEXTURE_BUDGET_MB")));
    // off also when the launcher's own environment had it, and the default cap is the card's
    qputenv("VICTORY_LEVELS_ON_DEMAND", "1");
    qputenv("VICTORY_TEXTURE_BUDGET_MB", "1");
    QVERIFY(!p->processEnvironment(tokens, {}, false).contains(QStringLiteral("VICTORY_TEXTURE_BUDGET_MB")));
    const QProcessEnvironment changed = p->processEnvironment(tokens, {{QStringLiteral("levelsOnDemand"), false}}, false, {{QStringLiteral("textureBudget"), QStringLiteral("8192")}});
    qunsetenv("VICTORY_LEVELS_ON_DEMAND");
    qunsetenv("VICTORY_TEXTURE_BUDGET_MB");
    QVERIFY(!changed.contains(QStringLiteral("VICTORY_LEVELS_ON_DEMAND")));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_TEXTURE_BUDGET_MB")), QStringLiteral("8192"));
    QCOMPARE(p->runArguments(tokens, {{QStringLiteral("levelsOnDemand"), false}}, {{QStringLiteral("textureBudget"), QStringLiteral("8192")}}),
             RunnerSpec::expand(p->launchArgs, tokens));
}

// larp starts the way its author's release does (its launch.ps1): only its own LARP_* variables, a
// Series S named, the stream budget before "--" (a switch listed ahead of Skip intro videos, so every
// launcher puts it there), and the title's own -skipToIIS after it, last.
void TestRunners::larpLaunchesAsItsRelease()
{
    const RunnerSpec* l = Runners::find(QStringLiteral("larp"));
    QVERIFY(l);
    QCOMPARE(l->executable, QStringLiteral("bin/larp.exe")); // the release package as its author ships it
    const QString exe = QDir::toNativeSeparators(QStringLiteral("/g/Game.exe"));
    const auto lockhart = l->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    const auto anaconda = l->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    const QStringList start{QStringLiteral("run"), exe, QStringLiteral("--execute"), QStringLiteral("--console")};
    QCOMPARE(l->runArguments(lockhart, {{QStringLiteral("streamBudget"), true}}, {}),
             (start + QStringList{QStringLiteral("series-s"), QStringLiteral("--stream-budget"), QStringLiteral("2000"), QStringLiteral("--"), QStringLiteral("-skipToIIS")}));
    QCOMPARE(l->runArguments(anaconda, {{QStringLiteral("skipIntro"), false}}, {}), (start + QStringList{QStringLiteral("series-x")}));

    qputenv("LARP_SHADER_REPLACE", "C:/elsewhere");
    qputenv("LARP_FRAME_RATE", "30");
    const QProcessEnvironment defaults = l->processEnvironment(lockhart, {}, false);
    const QProcessEnvironment thirty = l->processEnvironment(lockhart, {}, false, {{QStringLiteral("frameRate"), QStringLiteral("30")}});
    qunsetenv("LARP_SHADER_REPLACE");
    qunsetenv("LARP_FRAME_RATE");
    QStringList larp;
    for (const QString& name : defaults.keys())
        if (name.startsWith(QLatin1String("LARP_")))
            larp << name;
    larp.sort();
    QCOMPARE(larp, (QStringList{QStringLiteral("LARP_CACHE_DIR"), QStringLiteral("LARP_DATA_DIR"), QStringLiteral("LARP_DLSS_PATH"), QStringLiteral("LARP_FRAME_RATE"), QStringLiteral("LARP_FSR_PATH")}));
    QCOMPARE(defaults.value(QStringLiteral("LARP_FRAME_RATE")), QStringLiteral("60"));
    QCOMPARE(thirty.value(QStringLiteral("LARP_FRAME_RATE")), QStringLiteral("30"));
}

// Mandy and VIctory-LITE: neither publishes a release, so both are pinned commits built on this PC,
// and each one's switches come from its own sources. Mandy is the only runner that is not a VIctory
// fork and the only one whose workspace sits under a subfolder of its checkout.
void TestRunners::mandyAndVictoryLite()
{
    const QString gameExe = QStringLiteral("C:/Games/My Dump/game_scarlett_master.exe");
    const RunnerSpec* m = Runners::find(QStringLiteral("mandy"));
    QVERIFY(m);
    QCOMPARE(m->repo, QStringLiteral("ProjectLeonida/mandy"));
    QCOMPARE(m->licence, QStringLiteral("GPL-3.0"));
    QCOMPARE(m->install, RunnerSpec::Install::BuildFromSource);
    QCOMPARE(m->commit, QStringLiteral("b589e0fe0b627cb39402c30d60a7b17da66e8023"));
    QCOMPARE(m->tree, QStringLiteral("f64cf5171ad3c9d6e51bda77796e2b21f31318ff"));
    QVERIFY(m->isPinned()); // the feed stands it in on any OS, as it does for the other Windows-only runners
    QCOMPARE(m->executable, QStringLiteral("leonida.exe"));
    QCOMPARE(m->toolchains, (QStringList{QStringLiteral("git"), QStringLiteral("msvc"), QStringLiteral("rust")}));
    // its runtime is the d3d12/ workspace: the launcher's build steps run in the checkout root
    QCOMPARE(m->buildSteps.size(), 1);
    QCOMPARE(m->buildSteps.first(), (QStringList{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--profile"), QStringLiteral("diag"),
                                                 QStringLiteral("-p"), QStringLiteral("leonida"), QStringLiteral("--features"), QStringLiteral("diagnostics,mimalloc"),
                                                 QStringLiteral("--manifest-path"), QStringLiteral("d3d12/Cargo.toml")}));
    QCOMPARE(m->artifacts.size(), 1);
    QCOMPARE(m->artifacts.first().first, QStringLiteral("diag/leonida.exe"));
    QCOMPARE(m->artifacts.first().second, QStringLiteral("leonida.exe"));
    QVERIFY(m->fetches.isEmpty()); // the repository carries what the runtime build needs
    QVERIFY(m->buildNote.contains(QStringLiteral("long build")));
    QVERIFY(m->note.contains(QStringLiteral("Nothing goes online")));
    // its own console switch takes the game's setting
    const auto lockhart = m->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    QCOMPARE(RunnerSpec::expand(m->launchArgs, lockhart),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(gameExe), QStringLiteral("--execute"), QStringLiteral("--console"), QStringLiteral("series-s")}));
    QCOMPARE(RunnerSpec::expand(m->launchArgs, m->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0)).last(),
             QStringLiteral("series-x"));
    // every folder it writes is the runner's own, so moving the runner moves them
    QCOMPARE(m->configFile, QStringLiteral("{runnerDir}/data/leonida.toml"));
    QStringList env;
    for (const auto& [key, value] : m->environment)
        env << key + QLatin1Char('=') + QDir::fromNativeSeparators(RunnerSpec::expand(value, lockhart));
    const QString mandyDir = QDir::fromNativeSeparators(Paths::runnerDir(m->id));
    QVERIFY2(env.contains(QStringLiteral("LEONIDA_CONFIG=") + mandyDir + QStringLiteral("/data/leonida.toml")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("LEONIDA_CACHE_DIR=") + mandyDir + QStringLiteral("/cache")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("LEONIDA_DATA_DIR=") + mandyDir + QStringLiteral("/data")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("LEONIDA_PIPELINE_BOOK=1")), qPrintable(env.join(QLatin1Char(' '))));
    QCOMPARE(m->configPaths.size(), 3);
    // its own play script translates the title's shader archive first, then builds the pipelines earlier runs drew
    QVERIFY(m->supportsPrecache());
    QCOMPARE(m->precache.size(), 2);
    QCOMPARE(RunnerSpec::expand(m->precache.first().args, lockhart).mid(0, 2), (QStringList{QStringLiteral("shaders"), QStringLiteral("--jobs")}));
    QCOMPARE(RunnerSpec::expand(m->precache.first().args, lockhart).last(), QDir::toNativeSeparators(QStringLiteral("/g")));
    // no need on the shader step: a missing archive would end the warm-up before the pipelines after it
    QVERIFY(m->precache.first().needs.isEmpty());
    QCOMPARE(RunnerSpec::expand(m->precache.last().args, lockhart).mid(0, 2), (QStringList{QStringLiteral("warm"), QStringLiteral("--used")}));
    QCOMPARE(m->precache.last().parser, QStringLiteral("victory-warm"));
    QCOMPARE(m->precache.last().needs, QStringList{QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")});
    // its -Quality and no-vignette switches, off as in its play script, and two per-game choices; all
    // are variables leonida.exe run reads, and at their defaults none is set
    QStringList switches;
    for (const RunnerSpec::Option& o : m->options) {
        switches << o.key;
        QVERIFY2(!o.on && o.arguments.isEmpty() && o.offArguments.isEmpty(), qPrintable(o.key));
    }
    QCOMPARE(switches, (QStringList{QStringLiteral("quality"), QStringLiteral("noVignette")}));
    QStringList choices;
    for (const RunnerSpec::Setting& setting : m->settings) {
        choices << setting.key;
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(setting.arguments.isEmpty());
    }
    QCOMPARE(choices, (QStringList{QStringLiteral("fpsCap"), QStringLiteral("aspect")}));
    const QStringList mandyVariables{QStringLiteral("LEONIDA_RELAY"), QStringLiteral("LEONIDA_CARD_STEPS"), QStringLiteral("LEONIDA_VIPATCH_NO_VIGNETTE"),
                                     QStringLiteral("LEONIDA_FPS_CAP"), QStringLiteral("LEONIDA_ASPECT")};
    qputenv("LEONIDA_FPS_CAP", "10"); // a stray one in the launcher's own environment is not passed on
    const QProcessEnvironment mandyDefaults = m->processEnvironment(lockhart, {}, false);
    qunsetenv("LEONIDA_FPS_CAP");
    for (const QString& name : mandyVariables)
        QVERIFY2(!mandyDefaults.contains(name), qPrintable(name));
    const QProcessEnvironment mandyChosen = m->processEnvironment(lockhart, {{QStringLiteral("quality"), true}, {QStringLiteral("noVignette"), true}}, false,
                                                                 {{QStringLiteral("fpsCap"), QStringLiteral("0")}, {QStringLiteral("aspect"), QStringLiteral("21:9")}});
    QCOMPARE(mandyChosen.value(QStringLiteral("LEONIDA_RELAY")), QStringLiteral("1"));
    QCOMPARE(mandyChosen.value(QStringLiteral("LEONIDA_CARD_STEPS")), QStringLiteral("0"));
    QCOMPARE(mandyChosen.value(QStringLiteral("LEONIDA_VIPATCH_NO_VIGNETTE")), QStringLiteral("1"));
    QCOMPARE(mandyChosen.value(QStringLiteral("LEONIDA_FPS_CAP")), QStringLiteral("0"));
    QCOMPARE(mandyChosen.value(QStringLiteral("LEONIDA_ASPECT")), QStringLiteral("21:9"));
    QCOMPARE(m->processEnvironment(lockhart, {}, false, {{QStringLiteral("aspect"), QStringLiteral("auto")}}).value(QStringLiteral("LEONIDA_ASPECT")), QStringLiteral("auto"));
    QCOMPARE(m->runArguments(lockhart, {{QStringLiteral("quality"), true}}, {{QStringLiteral("fpsCap"), QStringLiteral("30")}}), RunnerSpec::expand(m->launchArgs, lockhart));

    const RunnerSpec* lite = Runners::find(QStringLiteral("victory-lite"));
    QVERIFY(lite);
    QCOMPARE(lite->repo, QStringLiteral("vix0e0e/VIctory-LITE"));
    QCOMPARE(lite->licence, QStringLiteral("GPL-3.0"));
    QCOMPARE(lite->install, RunnerSpec::Install::BuildFromSource);
    QCOMPARE(lite->commit, QStringLiteral("f702b8022a9f525787af5f804e97ec0b4cb2e5dd"));
    QCOMPARE(lite->tree, QStringLiteral("9c5fa4aa2f5c9ef3510ef1fbe5cdc77918176d99"));
    QVERIFY(lite->isPinned());
    QCOMPARE(lite->executable, QStringLiteral("victory.exe"));
    QCOMPARE(lite->buildSteps.size(), 1);
    QCOMPARE(lite->buildSteps.first(), (QStringList{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"),
                                                 QStringLiteral("victory"), QStringLiteral("--features"), QStringLiteral("diagnostics"), QStringLiteral("--bins"),
                                                 QStringLiteral("--target"), QStringLiteral("x86_64-pc-windows-msvc")}));
    QCOMPARE(lite->artifacts.size(), 1);
    QCOMPARE(lite->artifacts.first().first, QStringLiteral("x86_64-pc-windows-msvc/release/victory.exe"));
    QCOMPARE(lite->artifacts.first().second, QStringLiteral("victory.exe"));
    QVERIFY(lite->buildNote.contains(QStringLiteral("long build")));
    QVERIFY(lite->note.contains(QStringLiteral("hardware mesh shaders")));
    // its own 4 GB command line: always a Series S, as its Play-4GB-VRAM.cmd starts it, and declared
    // so the console row is pinned instead of silently ignored
    QCOMPARE(lite->consoleOnly, QStringLiteral("lockhart"));
    QVERIFY(lite->pinsConsole());
    QVERIFY(m->consoleOnly.isEmpty());
    const auto liteTokens = lite->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QCOMPARE(RunnerSpec::expand(lite->launchArgs, liteTokens),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(gameExe), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")}));
    // the switches are its own, each read from the environment for this game only
    QCOMPARE(lite->settings.size(), 10);
    QStringList declared;
    for (const RunnerSpec::Setting& setting : lite->settings) {
        QCOMPARE(setting.values.first(), QString()); // Default: nothing set, the profile's value stays
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(setting.arguments.isEmpty());
        declared << setting.variable;
    }
    QCOMPARE(declared, (QStringList{QStringLiteral("VICTORY_RENDER_SCALE"), QStringLiteral("VICTORY_DISPLAY_MODE"),
                                    QStringLiteral("VICTORY_TEXTURE_MAX_DIM"), QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP"), QStringLiteral("VICTORY_SHARPEN"),
                                    QStringLiteral("VICTORY_MAX_ANISO"), QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("VICTORY_MOUSE_SENS"),
                                    QStringLiteral("VICTORY_MOUSE_INVERT_Y"), QStringLiteral("VICTORY_WINDOW_MAX")}));
    QCOMPARE(lite->options.size(), 2); // its HUD and its 8 GB RAM profile: liteSettingsReachItsRuns
    QVERIFY(lite->settingEnvironment({}).isEmpty());
    const auto chosen = lite->settingEnvironment({{QStringLiteral("renderScale"), QStringLiteral("0.75")},
                                                  {QStringLiteral("texturePressure"), QStringLiteral("0")},
                                                  {QStringLiteral("textureMaxDim"), QStringLiteral("not a value it declares")}});
    QCOMPARE(chosen.size(), 2); // a value the runner does not declare is the runner's own default
    QVERIFY2(chosen.contains(qMakePair(QStringLiteral("VICTORY_RENDER_SCALE"), QStringLiteral("0.75"))), qPrintable(lite->settings.first().variable));
    QVERIFY2(chosen.contains(qMakePair(QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP"), QStringLiteral("0"))), qPrintable(lite->settings.at(3).variable));
    // its environment is its Play-4GB-VRAM.cmd profile, so an unchanged setting keeps those values
    QStringList liteEnv;
    for (const auto& [key, value] : lite->environment)
        liteEnv << key + QLatin1Char('=') + QDir::fromNativeSeparators(RunnerSpec::expand(value, liteTokens));
    QVERIFY2(liteEnv.contains(QStringLiteral("VICTORY_DISPLAY_MODE=1920x1080")), qPrintable(liteEnv.join(QLatin1Char(' '))));
    QVERIFY2(liteEnv.contains(QStringLiteral("VICTORY_RENDER_SCALE=0.5")), qPrintable(liteEnv.join(QLatin1Char(' '))));
    QVERIFY2(liteEnv.contains(QStringLiteral("VICTORY_TEXTURE_MAX_DIM=512")), qPrintable(liteEnv.join(QLatin1Char(' '))));
    QVERIFY2(liteEnv.contains(QStringLiteral("VICTORY_TEXTURE_PRESSURE_CAP=1")), qPrintable(liteEnv.join(QLatin1Char(' '))));
    QString skip;
    for (const QString& entry : liteEnv) {
        if (entry.startsWith(QStringLiteral("VICTORY_SKIP_PIPELINES=")))
            skip = entry;
    }
    QVERIFY2(skip.split(QLatin1Char(',')).size() >= 40, qPrintable(skip)); // its non-ray-tracing skip list
    QCOMPARE(lite->recommendFor, RunnerSpec::Vendor::Any);
    QCOMPARE(lite->recommendMinVramBytes, 2 * kGb);
    QCOMPARE(lite->recommendMaxVramBytes, 6 * kGb);
    QCOMPARE(lite->recommendMinRamBytes, 14 * kGb);
}

// Foxhound: a cool_fox fork that publishes tested Windows builds, so it is pinned to one release asset
// and its digest, with the switch set its own launcher tests. DLSS needs NVIDIA's Streamline, which
// the launcher leaves in the runner's own folder; Windows 10 needs Microsoft's runtime in D3D12/.
void TestRunners::foxhound()
{
    const QString gameExe = QStringLiteral("C:/Games/My Dump/game_scarlett_master.exe");
    const RunnerSpec* f = Runners::find(QStringLiteral("foxhound"));
    QVERIFY(f);
    QCOMPARE(f->name, QStringLiteral("Foxhound"));
    QCOMPARE(f->repo, QStringLiteral("readmet3xt-lab/foxhound"));
    QCOMPARE(f->licence, QStringLiteral("GPL-3.0"));
    QCOMPARE(f->install, RunnerSpec::Install::ReleaseAsset);
    QCOMPARE(f->releaseTag, QStringLiteral("v0.8.3.5"));
    QCOMPARE(f->assetName, QStringLiteral("foxhound-windows-x64.zip"));
    QCOMPARE(f->assetSha256, QStringLiteral("ee8459b799fb3400f403bb8d399684d39684f19eb61b76182994b40e52af53d4"));
    // its copy on the community mirror serves the same zip when GitHub does not
    QCOMPARE(f->downloadUrls(), (QStringList{QStringLiteral("https://github.com/readmet3xt-lab/foxhound/releases/download/v0.8.3.5/foxhound-windows-x64.zip"),
                                             QStringLiteral("https://git.gtahub.st/github/readmet3xt-lab--foxhound/releases/download/v0.8.3.5/foxhound-windows-x64.zip")}));
    QCOMPARE(f->executable, QStringLiteral("victory.exe"));
    QVERIFY(f->isPinned()); // the feed stands it in on any OS, as it does for the other Windows-only runners
    QVERIFY(f->toolchains.isEmpty()); // a release: nothing to build, and no tool notice blocks it
    QCOMPARE(f->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll")); // Windows 10 needs Microsoft's runtime beside it
    QVERIFY(f->runtimeHint.contains(QStringLiteral("get-d3d12")));
    QVERIFY(f->note.contains(QStringLiteral("Nothing goes online")));
    QVERIFY(f->note.contains(QStringLiteral("Windows 10")));
    QVERIFY(f->note.contains(QStringLiteral("get-d3d12")));
    QVERIFY(f->note.contains(QStringLiteral("unsigned")));
    QVERIFY(f->note.contains(QStringLiteral("Streamline")));
    QCOMPARE(f->recommendFor, RunnerSpec::Vendor::Nvidia);
    QVERIFY(f->recommendNeedsMeshShaders);
    QCOMPARE(f->recommendMinRamBytes, 30 * kGb);
    // the game's console setting reaches the runner's own console switch
    const auto tokens = f->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    QCOMPARE(RunnerSpec::expand(f->launchArgs, tokens),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(gameExe), QStringLiteral("--execute"), QStringLiteral("--console"),
                          QStringLiteral("series-s")}));
    QCOMPARE(RunnerSpec::expand(f->launchArgs, f->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0)).last(),
             QStringLiteral("series-x"));
    // every folder it writes is the runner's own, so moving the runner moves them
    QStringList env;
    for (const auto& [key, value] : f->environment)
        env << key + QLatin1Char('=') + QDir::fromNativeSeparators(RunnerSpec::expand(value, tokens));
    const QString runnerDir = QDir::fromNativeSeparators(Paths::runnerDir(f->id));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_GAME_DIR=") + QDir::fromNativeSeparators(QStringLiteral("/g"))), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_CACHE_DIR=") + runnerDir + QStringLiteral("/cache")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_DATA_DIR=") + runnerDir + QStringLiteral("/data")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_STREAMLINE_DIR=") + runnerDir + QStringLiteral("/streamline/bin/x64")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_LEAVE_OUT=02384a60fda6f2d0,731a39171b568298")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(env.contains(QStringLiteral("VICTORY_PIPELINE_BOOK=1")), qPrintable(env.join(QLatin1Char(' '))));
    QVERIFY2(f->clearEnvironment.contains(QStringLiteral("VICTORY_CONFIG")), "a stray config file must not win over the paths here");
    QVERIFY2(f->clearEnvironment.contains(QStringLiteral("VICTORY_KEYS")), "the game's own scripted keys are not this launcher's");
    // DLSS is a card switch, on by default; the mode and the rest are per-game choices
    QCOMPARE(f->options.size(), 1);
    QCOMPARE(f->options.first().key, QStringLiteral("dlss"));
    QVERIFY(f->options.first().on);
    QCOMPARE(f->options.first().environment, (QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_DLSS"), QStringLiteral("1")}}));
    QCOMPARE(f->settings.size(), 13);
    QStringList declared;
    for (const RunnerSpec::Setting& setting : f->settings) {
        QCOMPARE(setting.values.first(), QString()); // Default: nothing set, the profile's value stays
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(setting.arguments.isEmpty());
        QVERIFY(!setting.description.isEmpty());
        declared << setting.variable;
    }
    QCOMPARE(declared, (QStringList{QStringLiteral("VICTORY_NATIVE_1440P"), QStringLiteral("VICTORY_DLSS_MODE"), QStringLiteral("VICTORY_FRAMEGEN"),
                                    QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), QStringLiteral("VICTORY_VRAM_BUDGET_MB"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND"),
                                    QStringLiteral("VICTORY_DISPLAY"), QStringLiteral("VICTORY_AMBIENT"), QStringLiteral("VICTORY_LEAVE_OUT"),
                                    QStringLiteral("VICTORY_FRAMEGEN_FRAMES"), QStringLiteral("VICTORY_RENDER_1080P"), QStringLiteral("VICTORY_ADAPTER"), QStringLiteral("VICTORY_TEARING")}));
    QVERIFY(f->settingEnvironment({}).isEmpty());
    const auto chosen = f->settingEnvironment({{QStringLiteral("native1440"), QStringLiteral("1")},
                                               {QStringLiteral("dlssMode"), QStringLiteral("balanced")},
                                               {QStringLiteral("framegen"), QStringLiteral("1")},
                                               {QStringLiteral("fps"), QStringLiteral("16.667")},
                                               {QStringLiteral("vram"), QStringLiteral("12288")},
                                               {QStringLiteral("textures"), QStringLiteral("1")}});
    QCOMPARE(chosen.size(), 6);
    QVERIFY2(chosen.contains(qMakePair(QStringLiteral("VICTORY_NATIVE_1440P"), QStringLiteral("1"))), qPrintable(f->settings.first().variable));
    QVERIFY2(chosen.contains(qMakePair(QStringLiteral("VICTORY_FRAME_INTERVAL_MS"), QStringLiteral("16.667"))), qPrintable(f->settings.at(3).variable));
    // the same two steps cool_fox carries: shaders, then the pipelines earlier runs drew with
    QCOMPARE(f->precache.size(), 2);
    QCOMPARE(f->precache.first().parser, QStringLiteral("coolfox-shaders"));
    QCOMPARE(RunnerSpec::expand(f->precache.first().args, tokens).mid(0, 2), (QStringList{QStringLiteral("shaders"), QStringLiteral("--jobs")}));
    QCOMPARE(f->precache.last().parser, QStringLiteral("victory-warm"));
    QCOMPARE(RunnerSpec::expand(f->precache.last().args, tokens).mid(0, 2), (QStringList{QStringLiteral("warm"), QStringLiteral("--used")}));
    QCOMPARE(f->precache.last().needs, QStringList{QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")});
    QCOMPARE(f->stop, RunnerSpec::Stop::SysCommandClose);
    QCOMPARE(f->embed, RunnerSpec::Embed::Docked);
}

// The Whiplash team's two forks have no Git home: each is a source archive on the mirror, pinned by
// its SHA-256, built with cargo in the archive's root, and never a prebuilt program.
void TestRunners::whiplash()
{
    const QString gameExe = QStringLiteral("C:/Games/My Dump/game_scarlett_master.exe");
    for (const auto& [id, exe, vendor] : QList<std::tuple<QString, QString, RunnerSpec::Vendor>>{
             {QStringLiteral("whiplash-amd"), QStringLiteral("victory.exe"), RunnerSpec::Vendor::Amd},
             {QStringLiteral("whiplash-nvidia"), QStringLiteral("whiplash-nvidia.exe"), RunnerSpec::Vendor::Nvidia}}) {
        const RunnerSpec* w = Runners::find(id);
        QVERIFY2(w, qPrintable(id));
        QCOMPARE(w->install, RunnerSpec::Install::BuildFromSource);
        QVERIFY(w->buildsFromArchive());
        QVERIFY(w->commit.isEmpty() && w->repo.isEmpty() && w->remotes.isEmpty() && w->fetches.isEmpty());
        QCOMPARE(w->author, QStringLiteral("the Whiplash team"));
        QCOMPARE(w->licence, QStringLiteral("GPL-3.0-or-later"));
        QCOMPARE(w->recommendFor, vendor);
        QVERIFY(w->isPinned());
        QVERIFY(!w->releaseTag.isEmpty());
        QCOMPARE(w->pinnedVersion(), w->releaseTag);
        QCOMPARE(w->downloadUrl(), QStringLiteral("https://files.zortos.me/whiplash/%1/%2").arg(w->releaseTag, w->assetName));
        QCOMPARE(w->sourceLabel(), QStringLiteral("files.zortos.me/whiplash/%1/%2").arg(w->releaseTag, w->assetName));
        QVERIFY(w->assetName.endsWith(QLatin1String("-source.zip")));
        QCOMPARE(w->assetSha256.size(), 64);
        QCOMPARE(w->assetSha256, w->assetSha256.toLower());
        // built here: Rust and the C++ build tools, no Git (there is no repository to clone)
        QCOMPARE(w->requiredTools(), (QStringList{QStringLiteral("msvc"), QStringLiteral("rust")}));
        QCOMPARE(w->buildSteps, (QList<QStringList>{{QStringLiteral("cargo"), QStringLiteral("build"), QStringLiteral("--locked"), QStringLiteral("--release"), QStringLiteral("-p"),
                                                     QStringLiteral("victory"), QStringLiteral("--bins"), QStringLiteral("--target"), QStringLiteral("x86_64-pc-windows-msvc")}}));
        QCOMPARE(w->artifacts, (QList<QPair<QString, QString>>{{QStringLiteral("x86_64-pc-windows-msvc/release/") + exe, exe}}));
        QCOMPARE(w->executable, exe);
        QVERIFY(w->fileSha256.isEmpty() && w->copyFiles.isEmpty());
        QVERIFY(w->consoleOnly.isEmpty());
        QCOMPARE(w->precache.size(), 2);
        const auto tokens = w->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
        QCOMPARE(RunnerSpec::expand(w->precache.first().args, tokens), (QStringList{QStringLiteral("shaders"), QDir::toNativeSeparators(QStringLiteral("/g"))}));
        QCOMPARE(RunnerSpec::expand(w->precache.last().args, tokens), (QStringList{QStringLiteral("warm"), QStringLiteral("--used")}));
        QCOMPARE(w->precache.last().needs, QStringList{QStringLiteral("{cacheDir}/pipelines/known-pipelines.bin")});
        QStringList env;
        for (const auto& [key, value] : w->environment)
            env << key + QLatin1Char('=') + QDir::fromNativeSeparators(RunnerSpec::expand(value, tokens));
        QVERIFY2(env.contains(QStringLiteral("VICTORY_GAME_DIR=") + QFileInfo(gameExe).absolutePath()), qPrintable(env.join(QLatin1Char(' '))));
        QVERIFY2(env.contains(QStringLiteral("VICTORY_DATA_DIR=") + Paths::runnerDir(id) + QStringLiteral("/data")), qPrintable(env.join(QLatin1Char(' '))));
        QVERIFY2(env.contains(QStringLiteral("VICTORY_LOG=warn")), qPrintable(env.join(QLatin1Char(' '))));
        QVERIFY(w->clearEnvironment.contains(QStringLiteral("VICTORY_KEYS")));
    }

    // AMD: victory.exe run, the game's console, its launcher's Team default switch set
    const RunnerSpec* amd = Runners::find(QStringLiteral("whiplash-amd"));
    QCOMPARE(RunnerSpec::expand(amd->launchArgs, amd->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0)),
             (QStringList{QStringLiteral("run"), QDir::toNativeSeparators(gameExe), QStringLiteral("--console"), QStringLiteral("series-s"), QStringLiteral("--execute")}));
    QCOMPARE(RunnerSpec::expand(amd->launchArgs, amd->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0)).at(3), QStringLiteral("series-x"));
    QHash<QString, QString> team;
    for (const auto& [key, value] : amd->environment)
        team.insert(key, value);
    for (const auto& [key, value] : QList<QPair<QString, QString>>{{QStringLiteral("VICTORY_RELAY"), QStringLiteral("2")}, {QStringLiteral("VICTORY_THIN"), QStringLiteral("1")},
                                                                   {QStringLiteral("VICTORY_JOIN_PARTS"), QStringLiteral("8")}, {QStringLiteral("VICTORY_UPLOAD_AHEAD"), QStringLiteral("1")},
                                                                   {QStringLiteral("VICTORY_TITLE_PRIORITIES"), QStringLiteral("0")}, {QStringLiteral("VICTORY_SHOW_AFTER"), QStringLiteral("1")}})
        QCOMPARE(team.value(key), value);
    QVERIFY(!team.contains(QStringLiteral("VICTORY_AMBIENT")) && !team.contains(QStringLiteral("VICTORY_BVH_BUILDER"))); // switches, below

    // NVIDIA: whiplash-nvidia.exe play; --series-s only for a game set to Series S
    const RunnerSpec* nv = Runners::find(QStringLiteral("whiplash-nvidia"));
    QCOMPARE(RunnerSpec::expand(nv->launchArgs, nv->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0)),
             (QStringList{QStringLiteral("play"), QDir::toNativeSeparators(gameExe), QStringLiteral("--series-s")}));
    QCOMPARE(RunnerSpec::expand(nv->launchArgs, nv->tokens(QStringLiteral("/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0)),
             (QStringList{QStringLiteral("play"), QDir::toNativeSeparators(gameExe)}));
    QVERIFY(nv->environment.contains(qMakePair(QStringLiteral("VICTORY_HOME"), QStringLiteral("{runnerDir}"))));
}

// Every Whiplash switch reaches the runtime the way it reads it: environment for victory.exe, --set
// for whiplash-nvidia.exe play (which clears every other VICTORY_* variable it starts with).
void TestRunners::whiplashSettings()
{
    const QString gameExe = QStringLiteral("C:/g/game_scarlett_master.exe");
    const RunnerSpec* amd = Runners::find(QStringLiteral("whiplash-amd"));
    const auto amdTokens = amd->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QStringList keys;
    for (const RunnerSpec::Option& o : amd->options) {
        keys << o.key;
        QVERIFY2(!o.description.isEmpty() && !o.environment.isEmpty(), qPrintable(o.key));
        QVERIFY2(o.arguments.isEmpty() && o.offArguments.isEmpty(), qPrintable(o.key)); // victory.exe run reads its environment
    }
    QCOMPARE(keys, (QStringList{QStringLiteral("rayTracing"), QStringLiteral("ambient"), QStringLiteral("safeMode"), QStringLiteral("recordPipelines")}));
    // Whiplash's defaults: ray tracing and the ambient light on, safe mode and pipeline recording off
    const QProcessEnvironment defaults = amd->processEnvironment(amdTokens, {}, false);
    QCOMPARE(defaults.value(QStringLiteral("VICTORY_BVH_BUILDER")), QStringLiteral("1"));
    QCOMPARE(defaults.value(QStringLiteral("VICTORY_AMBIENT")), QStringLiteral("0.8"));
    QCOMPARE(defaults.value(QStringLiteral("VICTORY_THIN")), QStringLiteral("1"));
    QVERIFY(!defaults.contains(QStringLiteral("VICTORY_PIPELINE_BOOK")));
    QVERIFY(!defaults.contains(QStringLiteral("VICTORY_UNDER_WIDE")));
    QVERIFY(!defaults.contains(QStringLiteral("VICTORY_OUTPUT")));
    // what its own launcher never hands the game is not passed on from the launcher's environment
    const QStringList stray{QStringLiteral("VICTORY_FSR_4K"), QStringLiteral("VICTORY_FIDELITYFX_DIR"), QStringLiteral("VICTORY_FFX_SCALE"),
                            QStringLiteral("VICTORY_DISPLAY_MODE"), QStringLiteral("VICTORY_LEVELS_ON_DEMAND")};
    for (const QString& name : stray)
        qputenv(name.toUtf8().constData(), "1");
    const QProcessEnvironment cleared = amd->processEnvironment(amdTokens, {}, false);
    for (const QString& name : stray) {
        qunsetenv(name.toUtf8().constData());
        QVERIFY2(!cleared.contains(name), qPrintable(name));
    }
    // a toggle off leaves its variable out, also when the launcher's own environment had it
    qputenv("VICTORY_BVH_BUILDER", "1");
    const QProcessEnvironment changed = amd->processEnvironment(
        amdTokens, {{QStringLiteral("rayTracing"), false}, {QStringLiteral("ambient"), false}, {QStringLiteral("safeMode"), true}, {QStringLiteral("recordPipelines"), true}}, false,
        {{QStringLiteral("output"), QStringLiteral("1920x1080")}, {QStringLiteral("renderScale"), QStringLiteral("1.0")}, {QStringLiteral("log"), QStringLiteral("info")}});
    qunsetenv("VICTORY_BVH_BUILDER");
    QVERIFY(!changed.contains(QStringLiteral("VICTORY_BVH_BUILDER")));
    QVERIFY(!changed.contains(QStringLiteral("VICTORY_AMBIENT")));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_PIPELINE_BOOK")), QStringLiteral("1"));
    // safe mode is play.ps1 -Safe: its two switches off, and the three newer paths at their off values
    QCOMPARE(changed.value(QStringLiteral("VICTORY_UNDER_WIDE")), QStringLiteral("0"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_LAND_ECHO")), QStringLiteral("0"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_THIN")), QStringLiteral("0"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_JOIN_PARTS")), QStringLiteral("1"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_UPLOAD_AHEAD")), QStringLiteral("0"));
    // its Resolution list is these two together: 1080p native
    QCOMPARE(changed.value(QStringLiteral("VICTORY_OUTPUT")), QStringLiteral("1920x1080"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_RENDER_SCALE")), QStringLiteral("1.0"));
    QCOMPARE(changed.value(QStringLiteral("VICTORY_LOG")), QStringLiteral("info"));
    // nothing an AMD switch sets is an argument
    QCOMPARE(amd->runArguments(amdTokens, {{QStringLiteral("safeMode"), true}}, {{QStringLiteral("output"), QStringLiteral("1920x1080")}}),
             RunnerSpec::expand(amd->launchArgs, amdTokens));
    for (const RunnerSpec::Setting& setting : amd->settings) {
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(!setting.variable.isEmpty() && !setting.description.isEmpty());
    }

    const RunnerSpec* nv = Runners::find(QStringLiteral("whiplash-nvidia"));
    const auto nvTokens = nv->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    // every NVIDIA switch is an argument, since play keeps none of the environment's, and only on the side
    // away from Whiplash's default: a --set at every start would undo what its F1 menu saved
    for (const RunnerSpec::Option& o : nv->options) {
        QVERIFY2(o.environment.isEmpty(), qPrintable(o.key));
        const QStringList& away = o.on ? o.offArguments : o.arguments;
        QVERIFY2((o.on ? o.arguments : o.offArguments).isEmpty(), qPrintable(o.key));
        QCOMPARE(away.size(), 2);
        QCOMPARE(away.first(), QStringLiteral("--set"));
    }
    for (const RunnerSpec::Setting& setting : nv->settings) {
        QVERIFY2(setting.variable.isEmpty(), qPrintable(setting.key));
        QCOMPARE(setting.arguments.first(), QStringLiteral("--set"));
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
    }
    const auto at = [](const QStringList& args, const QString& name) {
        QString value = QStringLiteral("(absent)");
        for (int i = 0; i + 1 < args.size(); ++i) {
            if (args[i] == QLatin1String("--set") && args[i + 1].startsWith(name + QLatin1Char('=')))
                value = args[i + 1].mid(name.size() + 1);
        }
        return value;
    };
    // at the defaults nothing but the game is passed: its F1 menu's choices (or its own defaults) apply
    const QStringList plain = nv->runArguments(nvTokens, {}, {});
    QCOMPARE(plain, (QStringList{QStringLiteral("play"), QDir::toNativeSeparators(gameExe)}));
    // each switch turned away from its default reaches the run as that row's --set
    const QList<std::tuple<QString, QString, QString>> away = {
        {QStringLiteral("fullscreen"), QStringLiteral("VICTORY_FULLSCREEN"), QStringLiteral("1")},
        {QStringLiteral("bvh"), QStringLiteral("VICTORY_BVH_BUILDER"), QStringLiteral("1")},
        {QStringLiteral("reflections"), QStringLiteral("VICTORY_AMBIENT_SPECULAR"), QString()},
        {QStringLiteral("water"), QStringLiteral("VICTORY_WATER_LIGHT"), QStringLiteral("0")},
        {QStringLiteral("skipHaze"), QStringLiteral("VICTORY_LEAVE_OUT"), QString()},
        {QStringLiteral("fpsCounter"), QStringLiteral("VICTORY_FPS_LINE"), QStringLiteral("0")},
        {QStringLiteral("mouseCapture"), QStringLiteral("VICTORY_MOUSE_CAPTURE"), QStringLiteral("1")},
        {QStringLiteral("englishKeys"), QStringLiteral("VICTORY_IME_ENGLISH"), QStringLiteral("1")}};
    QCOMPARE(nv->options.size(), away.size());
    for (const auto& [key, name, value] : away) {
        const auto o = std::find_if(nv->options.begin(), nv->options.end(), [&key](const RunnerSpec::Option& x) { return x.key == key; });
        QVERIFY2(o != nv->options.end(), qPrintable(key));
        const QStringList flipped = nv->runArguments(nvTokens, {{key, !o->on}}, {});
        QCOMPARE(flipped.mid(2), (QStringList{QStringLiteral("--set"), name + QLatin1Char('=') + value}));
        QCOMPARE(nv->runArguments(nvTokens, {{key, o->on}}, {}), plain);
    }
    const QStringList chosen = nv->runArguments(nvTokens, {{QStringLiteral("fullscreen"), true}, {QStringLiteral("water"), false}, {QStringLiteral("fpsCounter"), false}},
                                                {{QStringLiteral("fps"), QStringLiteral("16667")}, {QStringLiteral("ambient"), QStringLiteral("0")},
                                                 {QStringLiteral("dlssPreset"), QStringLiteral("not one it declares")}});
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_FULLSCREEN")), QStringLiteral("1"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_WATER_LIGHT")), QStringLiteral("0"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_FPS_LINE")), QStringLiteral("0"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_AMBIENT_SPECULAR")), QStringLiteral("(absent)"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_FRAME_INTERVAL_US")), QStringLiteral("16667"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_AMBIENT")), QStringLiteral("0"));
    QCOMPARE(at(chosen, QStringLiteral("VICTORY_DLSS_PRESET")), QStringLiteral("(absent)"));
    // a global WHIPLASH_X would be copied over the launcher's VICTORY_X at its start: none reaches it
    const QStringList aliases = {QStringLiteral("WHIPLASH_HOME"), QStringLiteral("WHIPLASH_CONFIG"), QStringLiteral("WHIPLASH_GAME_DIR"), QStringLiteral("WHIPLASH_CACHE_DIR"),
                                 QStringLiteral("WHIPLASH_DATA_DIR"), QStringLiteral("WHIPLASH_LOG"), QStringLiteral("WHIPLASH_STREAMLINE_DIR"), QStringLiteral("WHIPLASH_FIDELITYFX_DIR")};
    for (const QString& name : aliases)
        qputenv(name.toUtf8().constData(), "D:/elsewhere");
    const QProcessEnvironment nvEnv = nv->processEnvironment(nvTokens, {}, false);
    for (const QString& name : aliases) {
        qunsetenv(name.toUtf8().constData());
        QVERIFY2(!nvEnv.contains(name), qPrintable(name));
    }
    QCOMPARE(QDir::fromNativeSeparators(nvEnv.value(QStringLiteral("VICTORY_HOME"))), QDir::fromNativeSeparators(QDir::toNativeSeparators(Paths::runnerDir(nv->id))));
    // its pre-cache keeps its own arguments: no switch reaches a shaders or warm step
    QCOMPARE(RunnerSpec::expand(nv->precache.last().args, nvTokens), (QStringList{QStringLiteral("warm"), QStringLiteral("--used")}));
}

// VIctory's Play command can otherwise hide a full first-start preload when frame generation is on.
// The launcher owns that work in its Warm-up page, so every VIctory process gets the opt-out.
void TestRunners::victoryRunnersDisableOwnPreload()
{
    const QByteArray old = qgetenv("VICTORY_WARMUP_RESTART");
    const auto restore = qScopeGuard([&] {
        if (old.isEmpty())
            qunsetenv("VICTORY_WARMUP_RESTART");
        else
            qputenv("VICTORY_WARMUP_RESTART", old);
    });
    qputenv("VICTORY_WARMUP_RESTART", "30");
    for (const char* id : {"victory-7900xtx", "victory-dexnom", "victory-nvidia", "victory-lite"}) {
        const RunnerSpec* spec = Runners::find(QString::fromLatin1(id));
        QVERIFY(spec);
        const auto tokens = spec->tokens(QString(), QString(), QString(), QStringLiteral("lockhart"), 0);
        const QProcessEnvironment env = spec->processEnvironment(tokens, {}, false);
        QVERIFY2(env.value(QStringLiteral("VICTORY_WARMUP_RESTART")) == QStringLiteral("0"), id);
    }
    qunsetenv("VICTORY_WARMUP_RESTART");
    const RunnerSpec* other = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(other);
    const auto tokens = other->tokens(QString(), QString(), QString(), QStringLiteral("lockhart"), 0);
    QVERIFY(!other->processEnvironment(tokens, {}, false).contains(QStringLiteral("VICTORY_WARMUP_RESTART")));
}

// The Direct3D 12 runtime Windows 10 does not have: the gate that refuses to start a runner until the
// file its program needs is beside it. The OS is faked here, as the screenshot lever does.
void TestRunners::runnerRuntimeOnWindows10()
{
    const RunnerSpec* m = Runners::find(QStringLiteral("mandy"));
    const RunnerSpec* lite = Runners::find(QStringLiteral("victory-lite"));
    const RunnerSpec* nv = Runners::find(QStringLiteral("victory-nvidia"));
    const RunnerSpec* wa = Runners::find(QStringLiteral("whiplash-amd"));
    const RunnerSpec* wn = Runners::find(QStringLiteral("whiplash-nvidia"));
    QVERIFY(m && lite && nv && wa && wn);
    QCOMPARE(m->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
    QVERIFY(!m->runtimeHint.isEmpty());
    QCOMPARE(lite->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
    QVERIFY(lite->runtimeHint.contains(QStringLiteral("1.620.2")));
    QCOMPARE(nv->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
    QCOMPARE(nv->runtimeFetchArgs, (QStringList{QStringLiteral("get-d3d12")}));
    QVERIFY(nv->runtimeHint.contains(QStringLiteral("get-d3d12")));
    for (const RunnerSpec* w : {wa, wn}) {
        QCOMPARE(w->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
        QVERIFY(w->runtimeFetchFromNuget);
        QVERIFY(w->runtimeFetchArgs.isEmpty());
        QVERIFY(w->runtimeHint.contains(QStringLiteral("launcher fetches")));
    }

    const QByteArray oldBuild = qgetenv("XSEMU_WINDOWS_BUILD");
    const auto restore = qScopeGuard([&] {
        if (oldBuild.isEmpty())
            qunsetenv("XSEMU_WINDOWS_BUILD");
        else
            qputenv("XSEMU_WINDOWS_BUILD", oldBuild);
    });
    qputenv("XSEMU_WINDOWS_BUILD", "22631");
    QVERIFY(m->runtimeProblem().isEmpty()); // Windows 11: its own Direct3D 12 is new enough
    qputenv("XSEMU_WINDOWS_BUILD", "19045");
    const QString problem = m->runtimeProblem();
    QVERIFY2(!problem.isEmpty(), "Windows 10 needs the file");
    QVERIFY2(problem.contains(QDir::toNativeSeparators(QDir(m->installDir()).filePath(QStringLiteral("D3D12/D3D12Core.dll")))), qPrintable(problem));
    QVERIFY2(problem.contains(QStringLiteral("Get-D3D12.cmd")), qPrintable(problem));
    QVERIFY2(lite->runtimeProblem().contains(QStringLiteral("D3D12Core.dll")), qPrintable(lite->runtimeProblem()));

    // the file where the program looks for it ends the refusal
    const QString dir = QDir(lite->installDir()).filePath(QStringLiteral("D3D12"));
    QVERIFY(QDir().mkpath(dir));
    QFile dll(QDir(dir).filePath(QStringLiteral("D3D12Core.dll")));
    QVERIFY(dll.open(QIODevice::WriteOnly));
    dll.write("a stand-in, not Microsoft's file");
    dll.close();
    QVERIFY(lite->runtimeProblem().isEmpty());
    QVERIFY(!m->runtimeProblem().isEmpty()); // Mandy's own folder still has none
    const RunnerSpec* fh = Runners::find(QStringLiteral("foxhound"));
    QVERIFY(fh);
    QCOMPARE(fh->runtimeFile, QStringLiteral("D3D12/D3D12Core.dll"));
    QVERIFY2(fh->runtimeProblem().contains(QStringLiteral("get-d3d12")), qPrintable(fh->runtimeProblem()));
    const QString fhDir = QDir(fh->installDir()).filePath(QStringLiteral("D3D12"));
    QVERIFY(QDir().mkpath(fhDir));
    QFile fhDll(QDir(fhDir).filePath(QStringLiteral("D3D12Core.dll")));
    QVERIFY(fhDll.open(QIODevice::WriteOnly));
    fhDll.write("a stand-in, not Microsoft's file");
    fhDll.close();
    QVERIFY(fh->runtimeProblem().isEmpty());
    qunsetenv("XSEMU_WINDOWS_BUILD");
    QDir(QDir(lite->dataDir())).removeRecursively();
    QDir(QDir(fh->dataDir())).removeRecursively();
}

// Which GPUs can draw the world at all with the VIctory forks: mesh shaders and shader model 6.6.
void TestRunners::meshShaderFamilies()
{
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 1650")));
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce RTX 3060")));
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce RTX 5090")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 1080")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 970")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QStringLiteral("NVIDIA Quadro P4000")));
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 6600")));
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 7900 XTX")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 580")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX Vega 64")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 5700 XT")));
    QVERIFY(Runners::gpuRunsMeshShaders(Runners::kVendorIntel, QStringLiteral("Intel Arc A770")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorIntel, QStringLiteral("Intel Iris Xe Graphics")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorIntel, QStringLiteral("Intel UHD Graphics 770")));
    QVERIFY(!Runners::gpuRunsMeshShaders(Runners::kVendorNvidia, QString()));

    // and through the recommendation: the low-VRAM window never offers it to a card that cannot draw
    auto all = [](const QString&) { return true; };
    const auto rec = [&all](quint32 vendor, const QString& name, int vramGb) {
        return Runners::recommend(vendor, name, quint64(vramGb) * kGb, 16 * kGb, all).runnerId;
    };
    QCOMPARE(rec(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 1650"), 4), QStringLiteral("victory-lite"));
    QCOMPARE(rec(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 6600"), 6), QStringLiteral("victory-lite"));
    QCOMPARE(rec(Runners::kVendorIntel, QStringLiteral("Intel Arc A770"), 6), QStringLiteral("victory-lite"));
    QCOMPARE(rec(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 1080"), 4), QStringLiteral("darner"));
    QCOMPARE(rec(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 580"), 4), QStringLiteral("victory-dexnom"));
    QCOMPARE(rec(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX Vega 64"), 4), QStringLiteral("victory-dexnom"));
    QCOMPARE(rec(Runners::kVendorIntel, QStringLiteral("Intel Iris Xe Graphics"), 6), QString());
}

// A game runs with what it chose while that names a runner, else the default. A choice that names no
// runner any more (the XSEmu Cores 0.3.0 offered) is passed over, never rewritten: the default takes
// its place, then the first installed runner, then none, and the stored settings stay as they were.
void TestRunners::defaultRunnerFallsBackToARunner()
{
    QTemporaryDir dir;
    const QByteArray env = qgetenv("XSEMU_RUNNERS_DIR");
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    Game game;
    game.folder = dir.filePath(QStringLiteral("Signal Garden"));
    game.identityName = QStringLiteral("Fixture.SignalGarden");
    const QString titleId = game.titleId();
    {
        AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
        settings.setDefaultRunner(QStringLiteral("xsemu-core"));
        settings.setGameOverride(titleId, QStringLiteral("runner"), QStringLiteral("xsemu"));
        RunnerManager m;
        m.setSettings(&settings);

        // nothing installed: no runner, so Play asks the player to pick one
        QVERIFY(m.defaultRunner(settings).isEmpty());
        QVERIFY(m.runnerFor(settings, titleId).isEmpty());
        QVERIFY(m.runnerFor(settings, QStringLiteral("11111111")).isEmpty());
        ProcessGate gate;
        EmulatorController emu(settings, gate);
        emu.setRunners(&m);
        QVERIFY(!emu.runnerFor(game));
        QCOMPARE(emu.checkLaunch(game).problem, EmulatorController::LaunchCheck::Problem::NoRunner);

        // one installed runner: both the game and the default fall back to it
        const RunnerSpec* k = Runners::find(QStringLiteral("kelvaroq"));
        QVERIFY(QDir().mkpath(QFileInfo(QDir(k->installDir()).filePath(k->executable)).absolutePath()));
        QFile exe(QDir(k->installDir()).filePath(k->executable));
        QVERIFY(exe.open(QIODevice::WriteOnly));
        exe.write("engine");
        exe.close();
        QFile rec(QDir(k->dataDir()).filePath(QStringLiteral("runner.json")));
        QVERIFY(rec.open(QIODevice::WriteOnly));
        rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), k->id}, {QStringLiteral("version"), k->pinnedVersion()}, {QStringLiteral("executable"), k->executable}}).toJson());
        rec.close();
        QVERIFY(m.isRunnable(k->id));
        QCOMPARE(m.defaultRunner(settings), k->id);
        QCOMPARE(m.runnerFor(settings, titleId), k->id);
        QCOMPARE(emu.runnerFor(game)->id, k->id);

        // a default the player chose wins over the fallback, installed or not
        settings.setDefaultRunner(QStringLiteral("darner"));
        QCOMPARE(m.runnerFor(settings, titleId), QStringLiteral("darner"));
        settings.setDefaultRunner(QStringLiteral("xsemu-core"));

        // the stored choices are untouched
        QCOMPARE(settings.defaultRunner(), QStringLiteral("xsemu-core"));
        QCOMPARE(settings.runnerFor(titleId), QStringLiteral("xsemu"));
    }
    resetLocations();
    qputenv("XSEMU_RUNNERS_DIR", env);
}

void TestRunners::portWatchLaunchContracts()
{
    const QString path = QStringLiteral("C:/Games/My Dump/game_scarlett_master.exe");
    for (const auto& [id, verb, executable, precaches] :
         {std::tuple{"victory-nvidia", "play", "victory.exe", true}, std::tuple{"xvalkyrie", "exec", "xvboot.exe", false},
          std::tuple{"openscarlett", "run", "openscarlett.exe", false}}) {
        const RunnerSpec* spec = Runners::find(QLatin1String(id));
        QVERIFY(spec);
        QCOMPARE(spec->executable, QLatin1String(executable));
        QCOMPARE(spec->supportsPrecache(), precaches);
        QCOMPARE(spec->install, RunnerSpec::Install::ReleaseAsset);
        const auto tokens = spec->tokens({}, path, {}, QStringLiteral("lockhart"), 0);
        QStringList args{QLatin1String(verb), QDir::toNativeSeparators(path)};
        if (precaches) {
            args << QStringLiteral("--series-s");
            QCOMPARE(spec->precache.size(), 1);
            QCOMPARE(spec->precache.first().args, QStringList{QStringLiteral("warm")});
            QCOMPARE(spec->assetName, spec->executable);
        }
        if (spec->id == QLatin1String("xvalkyrie")) // the game's console, and always offline
            args << QStringLiteral("--console") << QStringLiteral("series_s") << QStringLiteral("--set") << QStringLiteral("console.network_mode=offline");
        QCOMPARE(RunnerSpec::expand(spec->launchArgs, tokens), args);
    }
}

// XValkyrie's exec flags override its window's saved settings for one run: the game's console in its
// own spelling, offline always, and the player's choices only when they are not the default.
void TestRunners::xvalkyrieSettingsReachItsRuns()
{
    const RunnerSpec* xv = Runners::find(QStringLiteral("xvalkyrie"));
    QVERIFY(xv);
    const QString gameExe = QStringLiteral("C:/g/game_scarlett_master.exe");
    const QStringList lockhart = RunnerSpec::expand(xv->launchArgs, xv->tokens({}, gameExe, {}, QStringLiteral("lockhart"), 0));
    QCOMPARE(lockhart, (QStringList{QStringLiteral("exec"), QDir::toNativeSeparators(gameExe), QStringLiteral("--console"), QStringLiteral("series_s"),
                                    QStringLiteral("--set"), QStringLiteral("console.network_mode=offline")}));
    const auto tokens = xv->tokens({}, gameExe, {}, QStringLiteral("anaconda"), 0);
    const QStringList base = RunnerSpec::expand(xv->launchArgs, tokens);
    QCOMPARE(base.mid(2, 2), (QStringList{QStringLiteral("--console"), QStringLiteral("series_x")}));

    // at their defaults nothing is added, so what its own window saved applies
    QCOMPARE(xv->runArguments(tokens, {}, {}), base);
    QCOMPARE(xv->runArguments(tokens, {{QStringLiteral("mute"), false}}, {{QStringLiteral("backend"), QString()}, {QStringLiteral("fullscreen"), QString()}}), base);
    QCOMPARE(xv->processEnvironment(tokens, {{QStringLiteral("mute"), true}}, false).toStringList(), QProcessEnvironment::systemEnvironment().toStringList());

    QCOMPARE(xv->runArguments(tokens, {{QStringLiteral("mute"), true}}, {{QStringLiteral("backend"), QStringLiteral("d3d12")}, {QStringLiteral("fullscreen"), QStringLiteral("native")}}),
             (base + QStringList{QStringLiteral("--mute"), QStringLiteral("--api"), QStringLiteral("d3d12"), QStringLiteral("--fullscreen"), QStringLiteral("native")}));
    // a choice stored before the key moved to --api keeps its meaning; one it never offered is ignored
    QCOMPARE(xv->runArguments(tokens, {}, {{QStringLiteral("backend"), QStringLiteral("vulkan")}}), (base + QStringList{QStringLiteral("--api"), QStringLiteral("vulkan")}));
    QCOMPARE(xv->runArguments(tokens, {}, {{QStringLiteral("backend"), QStringLiteral("auto")}}), base);
    for (const RunnerSpec::Setting& setting : xv->settings) {
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(setting.variable.isEmpty());
    }
}

// OpenScarlett reads every switch from the environment its title inherits: its cache and saves go in
// the runner's folder, and the frame cap, null audio and background shader builds only when chosen.
void TestRunners::openScarlettSettingsReachItsRuns()
{
    const RunnerSpec* os = Runners::find(QStringLiteral("openscarlett"));
    QVERIFY(os);
    const QString gameExe = QStringLiteral("C:/g/game_scarlett_master.exe");
    const auto tokens = os->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    const QString runnerDir = QDir::fromNativeSeparators(Paths::runnerDir(os->id));
    QCOMPARE(QDir::fromNativeSeparators(os->resolvedCacheDir()), runnerDir + QStringLiteral("/cache"));

    // a stray variable in the launcher's own environment is not passed on
    qputenv("OPENSCARLETT_FCAP", "10");
    qputenv("OPENSCARLETT_AUDIO_NULL", "1");
    qputenv("OPENSCARLETT_ASYNC_PSO", "1");
    const QProcessEnvironment defaults = os->processEnvironment(tokens, {}, false);
    qunsetenv("OPENSCARLETT_FCAP");
    qunsetenv("OPENSCARLETT_AUDIO_NULL");
    qunsetenv("OPENSCARLETT_ASYNC_PSO");
    QCOMPARE(QDir::fromNativeSeparators(defaults.value(QStringLiteral("OPENSCARLETT_SHADER_CACHE"))), runnerDir + QStringLiteral("/cache"));
    QVERIFY(!defaults.contains(QStringLiteral("OPENSCARLETT_VFS_S"))); // its saves stay where earlier runs left them
    QCOMPARE(defaults.value(QStringLiteral("OPENSCARLETT_CONSOLE_TYPE")), QStringLiteral("lockhart"));
    for (const char* name : {"OPENSCARLETT_FCAP", "OPENSCARLETT_AUDIO_NULL", "OPENSCARLETT_ASYNC_PSO"})
        QVERIFY2(!defaults.contains(QLatin1String(name)), name);
    for (const RunnerSpec::Option& o : os->options)
        QVERIFY2(!o.on && o.arguments.isEmpty() && o.offArguments.isEmpty(), qPrintable(o.key));

    const QProcessEnvironment chosen = os->processEnvironment(tokens, {{QStringLiteral("nullAudio"), true}}, false,
                                                              {{QStringLiteral("fpsCap"), QStringLiteral("0")}});
    QCOMPARE(chosen.value(QStringLiteral("OPENSCARLETT_AUDIO_NULL")), QStringLiteral("1"));
    QVERIFY(!chosen.contains(QStringLiteral("OPENSCARLETT_ASYNC_PSO")));
    QCOMPARE(chosen.value(QStringLiteral("OPENSCARLETT_FCAP")), QStringLiteral("0")); // uncapped
    QCOMPARE(os->processEnvironment(tokens, {}, false, {{QStringLiteral("fpsCap"), QStringLiteral("30")}}).value(QStringLiteral("OPENSCARLETT_FCAP")), QStringLiteral("30"));
    // none of them is an argument; the backend still is
    const QStringList base = RunnerSpec::expand(os->launchArgs, tokens);
    QCOMPARE(os->runArguments(tokens, {{QStringLiteral("nullAudio"), true}}, {{QStringLiteral("fpsCap"), QStringLiteral("60")}}), base);
    QCOMPARE(os->runArguments(tokens, {}, {{QStringLiteral("backend"), QStringLiteral("vulkan")}}), (base + QStringList{QStringLiteral("--backend"), QStringLiteral("vulkan")}));
    for (const RunnerSpec::Setting& setting : os->settings) {
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
    }
}

// VIctory-NVIDIA's GitHub release went with the repository (HTTP 451): Darner, the same program under
// its new name, installs in its place. Its author's repository is on the community mirror now, with no releases
// yet, so the pinned exe comes from its mirrors (the copy of its gone Codeberg home serves it), pinned by
// its SHA-256, and the update check asks the same homes in the same order. Its switches are DARNER_*, its home
// is its own runner folder, MFG Unlocker stays off.
void TestRunners::darnerReplacesVictoryNvidia()
{
    const RunnerSpec* dn = Runners::find(QStringLiteral("darner"));
    const RunnerSpec* nv = Runners::find(QStringLiteral("victory-nvidia"));
    QVERIFY(dn && nv);
    QCOMPARE(nv->replacedBy, dn->id);
    QVERIFY(dn->replacedBy.isEmpty());

    // the pin: one exe from the tag's release, from the first of its homes that serves it, by its SHA-256
    QCOMPARE(dn->install, RunnerSpec::Install::ReleaseAsset);
    QCOMPARE(dn->releaseTag, QStringLiteral("v2026.12.01.02"));
    QCOMPARE(dn->assetSha256, QStringLiteral("58f8193edfbf0b34f1bf1fd49dcced1666bba9c7446907de11cfe4311b703c29"));
    QCOMPARE(dn->executable, QStringLiteral("darner.exe"));
    QCOMPARE(dn->assetName, dn->executable);
    QCOMPARE(dn->downloadUrls(), (QStringList{QStringLiteral("https://git.gtahub.st/TrustNo1/Darner/releases/download/v2026.12.01.02/darner.exe"),
                                              QStringLiteral("https://git.gtahub.st/github/codeberg.org--TrustNo1-Coder--Darner/releases/download/v2026.12.01.02/darner.exe"),
                                              QStringLiteral("https://github.com/tyr0nsur/Darner/releases/download/v2026.12.01.02/darner.exe")}));
    QCOMPARE(dn->sourceLabel(), QStringLiteral("community mirror: TrustNo1/Darner"));
    // a repository on a forge: the update check asks it, so a newer Darner is offered (without a repo it never was)
    QCOMPARE(RunnerUpdate::apiBase(*dn), QUrl(QStringLiteral("https://git.gtahub.st/api/v1")));

    // its command line: the game, a Series S, and MFG Unlocker off over whatever its F1 menu saved
    const QString game = QStringLiteral("C:/Games/My Dump/game_scarlett_master.exe");
    const auto tokens = dn->tokens(QStringLiteral("C:/Games/My Dump"), game, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    QCOMPARE(RunnerSpec::expand(dn->launchArgs, tokens),
             (QStringList{QStringLiteral("play"), QDir::toNativeSeparators(game), QStringLiteral("--series-s"), QStringLiteral("--set"),
                          QStringLiteral("DARNER_MFG_UNLOCKER=0"), QStringLiteral("--set"), QStringLiteral("DARNER_FORCE_MFG_RTX40=0")}));

    // its environment: DARNER_* only, its home in its runner folder, stray old names kept out
    qputenv("VICTORY_HOME", "C:/Users/someone/AppData/Local/victory");
    qputenv("VICTORY_MFG_UNLOCKER", "1");
    qputenv("DARNER_KEYS", "keys.txt");
    const QProcessEnvironment env = dn->processEnvironment(tokens, {}, false);
    qunsetenv("VICTORY_HOME");
    qunsetenv("VICTORY_MFG_UNLOCKER");
    qunsetenv("DARNER_KEYS");
    const QString runnerDir = QDir::toNativeSeparators(Paths::runnerDir(dn->id));
    QCOMPARE(env.value(QStringLiteral("DARNER_HOME")), runnerDir);
    QCOMPARE(QDir::fromNativeSeparators(env.value(QStringLiteral("DARNER_CACHE_DIR"))), QDir::fromNativeSeparators(runnerDir) + QStringLiteral("/cache"));
    QCOMPARE(QDir::fromNativeSeparators(env.value(QStringLiteral("DARNER_DATA_DIR"))), QDir::fromNativeSeparators(runnerDir) + QStringLiteral("/data"));
    QVERIFY(QDir::fromNativeSeparators(env.value(QStringLiteral("DARNER_GAME_DIR"))).endsWith(QStringLiteral("Games/My Dump")));
    QCOMPARE(env.value(QStringLiteral("DARNER_PIPELINE_BOOK")), QStringLiteral("1"));
    QVERIFY(!env.contains(QStringLiteral("VICTORY_HOME")));
    QVERIFY(!env.contains(QStringLiteral("VICTORY_MFG_UNLOCKER")));
    QVERIFY(!env.contains(QStringLiteral("DARNER_KEYS")));
    for (const auto& [name, value] : dn->environment)
        QVERIFY2(name.startsWith(QLatin1String("DARNER_")), qPrintable(name));

    // the per-game frame rate cap the VIctory-NVIDIA card offered, under the same key and its new name
    QCOMPARE(dn->settings.first().key, nv->settings.first().key);
    QCOMPARE(dn->settings.first().values, nv->settings.first().values);
    const QVariantMap thirty{{QStringLiteral("fps"), QStringLiteral("33333")}};
    QCOMPARE(dn->runArguments(tokens, {}, thirty).mid(7), (QStringList{QStringLiteral("--set"), QStringLiteral("DARNER_FRAME_INTERVAL_US=33333")}));

    // the pre-cache is its preload
    QVERIFY(dn->supportsPrecache());
    QCOMPARE(dn->precache.size(), 1);
    QCOMPARE(dn->precache.first().args, QStringList{QStringLiteral("preload")});
    QCOMPARE(dn->precache.first().parser, QStringLiteral("darner-preload"));
    QVERIFY(dn->precache.first().needs.isEmpty());
    QVERIFY2(dn->precache.first().label.isEmpty(), "the parser names each phase of the preload");

    // the launcher: Darner installs, VIctory-NVIDIA does not any more, and neither asks for updates
    resetLocations();
    RunnerManager m;
    QCOMPARE(m.status(dn->id).state, RunnerManager::State::NotInstalled);
    QVERIFY(m.isInstallable(dn->id));
    QCOMPARE(m.status(nv->id).state, RunnerManager::State::Unavailable);
    QVERIFY(!m.isInstallable(nv->id));
    QString error;
    QVERIFY(!m.install(nv->id, &error));
    QVERIFY2(error.contains(QStringLiteral("Darner replaces it")), qPrintable(error));
    QVERIFY(!QFileInfo::exists(nv->installDir()));

    // a download of it that failed before (its repository answers 451) leaves no Try again behind
    QVERIFY(QDir().mkpath(nv->dataDir()));
    {
        QFile failed(RunnerInstall::failurePath(nv->id));
        QVERIFY(failed.open(QIODevice::WriteOnly));
        failed.write(QJsonDocument(QJsonObject{{QStringLiteral("error"), QStringLiteral("HTTP 451")}}).toJson());
    }
    QCOMPARE(m.status(nv->id).state, RunnerManager::State::Unavailable);
    QVERIFY(m.status(nv->id).error.isEmpty());
    QVERIFY(QFile::remove(RunnerInstall::failurePath(nv->id)));

    // a copy installed before keeps running as it is: no update, no repair offered, nothing deleted
    const QString exe = QDir(nv->installDir()).filePath(nv->executable);
    QVERIFY(QDir().mkpath(QFileInfo(exe).absolutePath()));
    {
        QFile program(exe);
        QVERIFY(program.open(QIODevice::WriteOnly));
        program.write("fixture");
        QFile rec(QDir(nv->dataDir()).filePath(QStringLiteral("runner.json")));
        QVERIFY(rec.open(QIODevice::WriteOnly | QIODevice::Truncate));
        rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), nv->id}, {QStringLiteral("version"), QStringLiteral("v2026.11.29.01")},
                                            {QStringLiteral("executable"), nv->executable}})
                      .toJson());
    }
    const RunnerManager::Status kept = m.status(nv->id);
    QCOMPARE(kept.state, RunnerManager::State::Installed);
    QVERIFY(kept.updateVersion.isEmpty());
    QVERIFY(m.isRunnable(nv->id));
    QVERIFY(m.isInstallable(nv->id));
    QVERIFY(QFileInfo::exists(exe));
    QVERIFY(QDir(nv->dataDir()).removeRecursively());
}

// A variable an option or a setting sets is the launcher's to choose: with the option off, or the setting
// at its default, one in the launcher's own environment does not reach the runner.
void TestRunners::optionAndSettingVariablesAreNeverInherited()
{
    RunnerSpec spec;
    spec.id = QStringLiteral("inherit-test");
    spec.environment = {{QStringLiteral("XSEMU_TEST_FIXED"), QStringLiteral("fixed")}};
    spec.options = {{QStringLiteral("rt"), QStringLiteral("Ray tracing"), QStringLiteral("t"), false, {{QStringLiteral("XSEMU_TEST_RT"), QStringLiteral("1")}}, {}, {}}};
    spec.settings = {{QStringLiteral("scale"), QStringLiteral("Scale"), QStringLiteral("t"), {QStringLiteral("Default"), QStringLiteral("Half")},
                      {QString(), QStringLiteral("0.5")}, QStringLiteral("XSEMU_TEST_SCALE"), {}}};
    qputenv("XSEMU_TEST_RT", "1");
    qputenv("XSEMU_TEST_SCALE", "0.75");
    qputenv("XSEMU_TEST_OTHER", "kept");
    const QProcessEnvironment off = spec.processEnvironment({}, {}, false);
    const QProcessEnvironment on = spec.processEnvironment({}, {{QStringLiteral("rt"), true}}, false, {{QStringLiteral("scale"), QStringLiteral("0.5")}});
    qunsetenv("XSEMU_TEST_RT");
    qunsetenv("XSEMU_TEST_SCALE");
    qunsetenv("XSEMU_TEST_OTHER");
    QVERIFY(!off.contains(QStringLiteral("XSEMU_TEST_RT")));
    QVERIFY(!off.contains(QStringLiteral("XSEMU_TEST_SCALE")));
    QCOMPARE(off.value(QStringLiteral("XSEMU_TEST_OTHER")), QStringLiteral("kept"));
    QCOMPARE(off.value(QStringLiteral("XSEMU_TEST_FIXED")), QStringLiteral("fixed"));
    QCOMPARE(on.value(QStringLiteral("XSEMU_TEST_RT")), QStringLiteral("1"));
    QCOMPARE(on.value(QStringLiteral("XSEMU_TEST_SCALE")), QStringLiteral("0.5"));
}

// VIctory-SandBar: installed from its GitHub release (the zip whose SHA-256 its .sha256 publishes),
// started with `victory play`, its home in its own runner folder, MFG Unlocker off.
void TestRunners::sandbarRunner()
{
    const RunnerSpec* sb = Runners::find(QStringLiteral("sandbar"));
    QVERIFY(sb);
    QCOMPARE(sb->name, QStringLiteral("SandBar"));
    QCOMPARE(sb->repo, QStringLiteral("SandBar-developer/VIctory-SandBar"));
    QCOMPARE(sb->licence, QStringLiteral("GPL-3.0-or-later"));
    QCOMPARE(sb->install, RunnerSpec::Install::ReleaseAsset);
    QVERIFY(sb->isPinned());
    // the pin moves with each release (pin_runners.py), so only its shape is checked: a vX.Y.Z tag, the
    // zip named for that version and a commit, its SHA-256, and the release's download URL
    const QRegularExpressionMatch tag = QRegularExpression(QStringLiteral("^v(\\d+\\.\\d+\\.\\d+)$")).match(sb->pinnedVersion());
    QVERIFY2(tag.hasMatch(), qPrintable(sb->pinnedVersion()));
    QVERIFY2(QRegularExpression(QStringLiteral("^VIctory-SandBar-%1-[0-9a-f]{8}\\.zip$").arg(QRegularExpression::escape(tag.captured(1)))).match(sb->assetName).hasMatch(),
             qPrintable(sb->assetName));
    QVERIFY(QRegularExpression(QStringLiteral("^[0-9a-f]{64}$")).match(sb->assetSha256).hasMatch());
    QCOMPARE(sb->downloadUrl(), QStringLiteral("https://github.com/SandBar-developer/VIctory-SandBar/releases/download/%1/%2").arg(sb->pinnedVersion(), sb->assetName));
    QCOMPARE(sb->executable, QStringLiteral("victory.exe"));
    QCOMPARE(sb->recommendFor, RunnerSpec::Vendor::Nvidia);
    QVERIFY(sb->recommendNeedsGpuUploadHeaps);
    QVERIFY(sb->disclaimer.contains(QStringLiteral("Windows 11 24H2 (build 26100)")));
    QVERIFY(sb->disclaimer.contains(QStringLiteral("RTX 20 and GTX 16")));
    QVERIFY(sb->replacedBy.isEmpty());
    // ahead of Darner in the list, which stays installable and selectable
    const QList<RunnerSpec>& list = Runners::curated();
    const auto at = [&list](const char* id) {
        return std::find_if(list.begin(), list.end(), [id](const RunnerSpec& r) { return r.id == QLatin1String(id); }) - list.begin();
    };
    QVERIFY(at("sandbar") < at("darner"));
    QVERIFY(Runners::find(QStringLiteral("darner"))->replacedBy.isEmpty());

    const QString gameExe = QStringLiteral("C:/g/game_scarlett_master.exe");
    const auto seriesS = sb->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    const QStringList mfgOff = {QStringLiteral("--set"), QStringLiteral("VICTORY_MFG_UNLOCKER=0"), QStringLiteral("--set"), QStringLiteral("VICTORY_FORCE_MFG_RTX40=0")};
    QCOMPARE(sb->runArguments(seriesS, {}, {}), QStringList({QStringLiteral("play"), QDir::toNativeSeparators(gameExe), QStringLiteral("--series-s")}) + mfgOff);
    const auto seriesX = sb->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("anaconda"), 0);
    QCOMPARE(sb->runArguments(seriesX, {}, {}), QStringList({QStringLiteral("play"), QDir::toNativeSeparators(gameExe)}) + mfgOff);

    // its home is the runner folder; a launcher-wide cache folder or config never reaches it
    qputenv("VICTORY_CACHE_DIR", "D:/elsewhere");
    qputenv("VICTORY_CONFIG", "D:/elsewhere/victory.toml");
    const QProcessEnvironment env = sb->processEnvironment(seriesS, {}, false);
    qunsetenv("VICTORY_CACHE_DIR");
    qunsetenv("VICTORY_CONFIG");
    QCOMPARE(QDir::fromNativeSeparators(env.value(QStringLiteral("VICTORY_HOME"))), sb->dataDir());
    QVERIFY(QDir::fromNativeSeparators(env.value(QStringLiteral("VICTORY_GAME_DIR"))).endsWith(QStringLiteral(":/g")));
    QCOMPARE(QDir::fromNativeSeparators(env.value(QStringLiteral("VICTORY_DATA_DIR"))), sb->dataDir() + QStringLiteral("/data"));
    QVERIFY(!env.contains(QStringLiteral("VICTORY_CACHE_DIR")));
    QVERIFY(!env.contains(QStringLiteral("VICTORY_CONFIG")));
    QCOMPARE(sb->resolvedCacheDir(), sb->dataDir() + QStringLiteral("/cache"));

    // the pre-cache is its preload, read with Darner's parser (the same lines)
    QVERIFY(sb->supportsPrecache());
    QCOMPARE(sb->precache.size(), 1);
    QCOMPARE(sb->precache.first().args, QStringList{QStringLiteral("preload")});
    QCOMPARE(sb->precache.first().parser, QStringLiteral("darner-preload"));
    QCOMPARE(sb->precacheMethod, QStringLiteral("victory.exe preload"));
}

// Every switch and per-game choice on a `play` runner's card (SandBar, Darner) reaches its run as a
// --set, which wins over what its F1 menu saved; at the runner's default a switch passes nothing, so the
// F1 menu rules. switches: key and the --set its other side passes; settings: key, value and its --set.
static void menuChoicesReachRuns(const QString& id, const QList<QPair<QString, QString>>& switches, const QList<std::tuple<QString, QString, QString>>& settings)
{
    const RunnerSpec* r = Runners::find(id);
    QVERIFY(r);
    const QString gameExe = QStringLiteral("C:/g/game_scarlett_master.exe");
    const auto tokens = r->tokens(QStringLiteral("C:/g"), gameExe, QStringLiteral("T"), QStringLiteral("lockhart"), 0);
    const QStringList base = r->runArguments(tokens, {}, {});
    const auto extra = [&](const QHash<QString, bool>& choices, const QVariantMap& overrides) { return r->runArguments(tokens, choices, overrides).mid(base.size()); };
    const auto set = [](const QString& nameValue) { return QStringList{QStringLiteral("--set"), nameValue}; };

    QCOMPARE(r->options.size(), switches.size());
    for (const auto& [key, nameValue] : switches) {
        const auto option = std::find_if(r->options.begin(), r->options.end(), [&key](const RunnerSpec::Option& o) { return o.key == key; });
        QVERIFY2(option != r->options.end(), qPrintable(key));
        QVERIFY2(!option->description.isEmpty() && option->environment.isEmpty(), qPrintable(key)); // `play` clears its environment
        QVERIFY2(extra({{key, option->on}}, {}).isEmpty(), qPrintable(key));
        QCOMPARE(extra({{key, !option->on}}, {}), set(nameValue));
    }
    QCOMPARE(r->settings.size(), settings.size());
    for (const RunnerSpec::Setting& setting : r->settings) {
        QCOMPARE(setting.values.first(), QString());
        QCOMPARE(setting.labels.size(), setting.values.size());
        QVERIFY(!setting.description.isEmpty() && setting.variable.isEmpty());
        for (const QString& value : setting.values.mid(1))
            QVERIFY2(!value.isEmpty(), qPrintable(setting.key)); // an empty --set reads as on for some of its switches
    }
    for (const auto& [key, value, nameValue] : settings) {
        QVERIFY2(extra({}, {{key, value}}) == set(nameValue), qPrintable(key));
        // nothing reaches the environment: `play` would clear it
        QVERIFY(r->settingEnvironment({{key, value}}).isEmpty());
    }
    // a value the runner does not declare is ignored
    QVERIFY(extra({}, {{QStringLiteral("vram"), QStringLiteral("999999")}}).isEmpty());
}

void TestRunners::sandbarSettingsReachItsRuns()
{
    const QList<QPair<QString, QString>> switches = {{QStringLiteral("fullscreen"), QStringLiteral("VICTORY_FULLSCREEN=1")},
                                                     {QStringLiteral("fpsLine"), QStringLiteral("VICTORY_FPS_LINE=0")},
                                                     {QStringLiteral("reflections"), QStringLiteral("VICTORY_AMBIENT_SPECULAR=1")},
                                                     {QStringLiteral("mouseKeyboard"), QStringLiteral("VICTORY_MNK=1")},
                                                     {QStringLiteral("mouseCapture"), QStringLiteral("VICTORY_MOUSE_CAPTURE=1")},
                                                     {QStringLiteral("englishKeys"), QStringLiteral("VICTORY_IME_ENGLISH=1")}};
    const QList<std::tuple<QString, QString, QString>> settings = {
        {QStringLiteral("fps"), QStringLiteral("16667"), QStringLiteral("VICTORY_FRAME_INTERVAL_US=16667")},
        {QStringLiteral("vram"), QStringLiteral("8192"), QStringLiteral("VICTORY_VRAM_BUDGET_MB=8192")},
        {QStringLiteral("dlssPreset"), QStringLiteral("auto"), QStringLiteral("VICTORY_DLSS_PRESET=auto")},
        {QStringLiteral("ambient"), QStringLiteral("0"), QStringLiteral("VICTORY_AMBIENT=0")},
        {QStringLiteral("fog"), QStringLiteral("1.5"), QStringLiteral("VICTORY_AMBIENT_AIR=1.5")},
        {QStringLiteral("shadowLift"), QStringLiteral("0.15"), QStringLiteral("VICTORY_SHADOW_LIFT=0.15")},
        {QStringLiteral("leaveOut"), QStringLiteral("731a39171b568298"), QStringLiteral("VICTORY_LEAVE_OUT=731a39171b568298")},
        {QStringLiteral("controls"), QStringLiteral("gamepad"), QStringLiteral("VICTORY_CONTROLS=gamepad")}};
    menuChoicesReachRuns(QStringLiteral("sandbar"), switches, settings);
    const RunnerSpec* sb = Runners::find(QStringLiteral("sandbar"));
    QVERIFY(std::find_if(sb->options.begin(), sb->options.end(), [](const RunnerSpec::Option& o) { return o.key == QLatin1String("fpsLine"); })->on);
}

// Darner's F1 menu rows on its card and Game details, delivered the same way
void TestRunners::darnerSettingsReachItsRuns()
{
    const QList<QPair<QString, QString>> switches = {{QStringLiteral("fullscreen"), QStringLiteral("DARNER_FULLSCREEN=1")},
                                                     {QStringLiteral("fpsLine"), QStringLiteral("DARNER_FPS_LINE=0")},
                                                     {QStringLiteral("reflections"), QStringLiteral("DARNER_AMBIENT_SPECULAR=1")},
                                                     {QStringLiteral("mouseKeyboard"), QStringLiteral("DARNER_MNK=1")},
                                                     {QStringLiteral("mouseCapture"), QStringLiteral("DARNER_MOUSE_CAPTURE=1")},
                                                     {QStringLiteral("englishKeys"), QStringLiteral("DARNER_IME_ENGLISH=1")},
                                                     {QStringLiteral("vehicleCenter"), QStringLiteral("DARNER_VEHICLE_AUTO_CENTER=1")}};
    const QList<std::tuple<QString, QString, QString>> settings = {
        {QStringLiteral("fps"), QStringLiteral("16667"), QStringLiteral("DARNER_FRAME_INTERVAL_US=16667")},
        {QStringLiteral("textureQuality"), QStringLiteral("half"), QStringLiteral("DARNER_TEXTURE_QUALITY=half")},
        {QStringLiteral("vram"), QStringLiteral("8192"), QStringLiteral("DARNER_VRAM_BUDGET_MB=8192")},
        {QStringLiteral("dlssPreset"), QStringLiteral("auto"), QStringLiteral("DARNER_DLSS_PRESET=auto")},
        {QStringLiteral("sharpen"), QStringLiteral("0.35"), QStringLiteral("DARNER_SHARPEN=0.35")},
        {QStringLiteral("ambient"), QStringLiteral("0"), QStringLiteral("DARNER_AMBIENT=0")},
        {QStringLiteral("fog"), QStringLiteral("1.5"), QStringLiteral("DARNER_AMBIENT_AIR=1.5")},
        {QStringLiteral("shadowLift"), QStringLiteral("0.15"), QStringLiteral("DARNER_SHADOW_LIFT=0.15")},
        {QStringLiteral("controls"), QStringLiteral("dualsense"), QStringLiteral("DARNER_CONTROLS=dualsense")}};
    menuChoicesReachRuns(QStringLiteral("darner"), switches, settings);
}

// Direct3D 12 GPU upload heaps: what Direct3D 12 answered decides; without an answer, the Windows build
// and the card's name do.
void TestRunners::sandbarUploadHeapDetection()
{
    using H = GpuUploadHeaps;
    const quint32 nv = Runners::kVendorNvidia;
    const QString rtx4080 = QStringLiteral("NVIDIA GeForce RTX 4080");
    // the runtime's answer wins over everything else
    QVERIFY(Runners::gpuUploadHeapsProblem(26100, nv, rtx4080, H::Supported).isEmpty());
    QVERIFY(Runners::gpuUploadHeapsProblem(26200, nv, rtx4080, H::Unsupported).contains(QStringLiteral("resizable BAR")));
    // no answer: build 26100 and up, and a GeForce RTX 30 or newer
    QVERIFY(Runners::gpuUploadHeapsProblem(26100, nv, rtx4080, H::Unknown).isEmpty());
    QVERIFY(Runners::gpuUploadHeapsProblem(26200, nv, QStringLiteral("NVIDIA GeForce RTX 3060 Laptop GPU"), H::Unknown).isEmpty());
    QVERIFY(Runners::gpuUploadHeapsProblem(26100, nv, QStringLiteral("NVIDIA GeForce RTX 5090"), H::Unknown).isEmpty());
    for (int build : {22631, 19045}) {
        const QString why = Runners::gpuUploadHeapsProblem(build, nv, rtx4080, H::Unknown);
        QVERIFY2(why.contains(QString::number(build)) && why.contains(QStringLiteral("26100")), qPrintable(why));
    }
    QVERIFY(Runners::gpuUploadHeapsProblem(0, nv, rtx4080, H::Unknown).contains(QStringLiteral("could not be read")));
    for (const char* turing : {"NVIDIA GeForce RTX 2080 Ti", "NVIDIA GeForce RTX 2060 SUPER", "NVIDIA GeForce GTX 1660 Ti", "NVIDIA GeForce GTX 1650", "NVIDIA TITAN RTX",
                               "Quadro RTX 5000"}) {
        const QString why = Runners::gpuUploadHeapsProblem(26100, nv, QLatin1String(turing), H::Unknown);
        QVERIFY2(why.contains(QStringLiteral("RTX 20 or GTX 16")), turing);
    }
    for (const char* older : {"NVIDIA GeForce GTX 1080", "NVIDIA GeForce GTX 970"})
        QVERIFY2(Runners::gpuUploadHeapsProblem(26100, nv, QLatin1String(older), H::Unknown).contains(QStringLiteral("RTX 30 or newer")), older);
    QVERIFY(!Runners::gpuUploadHeapsProblem(26100, Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 7900 XTX"), H::Unknown).isEmpty());
}

// SandBar is the NVIDIA pick only where its memory model can work; elsewhere Darner is, and the reason
// carries SandBar's disclaimer.
void TestRunners::sandbarRecommendation()
{
    using H = GpuUploadHeaps;
    auto all = [](const QString&) { return true; };
    const auto vram = [](int gigabytes) { return quint64(gigabytes) * kGb; };
    const QString rtx4080 = QStringLiteral("NVIDIA GeForce RTX 4080");
    const Runners::PcFeatures win11_24h2{26100, H::Unknown};

    const auto picked = Runners::recommend(Runners::kVendorNvidia, rtx4080, vram(16), 32 * kGb, all, win11_24h2);
    QCOMPARE(picked.runnerId, QStringLiteral("sandbar"));
    QVERIFY(picked.reason.contains(QStringLiteral("SandBar continues the TrustNo1 NVIDIA fork")));
    QVERIFY(!picked.reason.contains(QStringLiteral("not recommended")));
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, rtx4080, vram(16), 32 * kGb, all, {26100, H::Supported}).runnerId, QStringLiteral("sandbar"));

    const RunnerSpec* sb = Runners::find(QStringLiteral("sandbar"));
    // an older Windows, an RTX 20 card, or Direct3D 12 saying no: Darner, with the disclaimer as the reason
    for (const auto& [pc, gpu] : QList<QPair<Runners::PcFeatures, QString>>{{{22631, H::Unknown}, rtx4080},
                                                                          {{19045, H::Unknown}, rtx4080},
                                                                          {win11_24h2, QStringLiteral("NVIDIA GeForce RTX 2080 SUPER")},
                                                                          {{26100, H::Unsupported}, rtx4080}}) {
        const auto rec = Runners::recommend(Runners::kVendorNvidia, gpu, vram(16), 32 * kGb, all, pc);
        QCOMPARE(rec.runnerId, QStringLiteral("darner"));
        QVERIFY2(rec.reason.contains(QStringLiteral("Darner (formerly the TrustNo1 NVIDIA fork)")), qPrintable(rec.reason));
        QVERIFY2(rec.reason.contains(QStringLiteral("SandBar is not recommended here")), qPrintable(rec.reason));
        QVERIFY2(rec.reason.contains(sb->disclaimer), qPrintable(rec.reason));
    }
    // less RAM than it asks for, or a GTX 10 card with no mesh shaders: Darner, nothing said of SandBar
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, rtx4080, vram(16), 16 * kGb, all, win11_24h2).runnerId, QStringLiteral("darner"));
    const auto gtx = Runners::recommend(Runners::kVendorNvidia, QStringLiteral("NVIDIA GeForce GTX 1080"), vram(8), 32 * kGb, all, win11_24h2);
    QCOMPARE(gtx.runnerId, QStringLiteral("darner"));
    QVERIFY(!gtx.reason.contains(QStringLiteral("SandBar")));
    // not installable here (on Linux, or not pinned): Darner
    auto withoutSandbar = [](const QString& id) { return id != QLatin1String("sandbar"); };
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, rtx4080, vram(16), 32 * kGb, withoutSandbar, win11_24h2).runnerId, QStringLiteral("darner"));
    // an AMD card never gets it
    QVERIFY(Runners::recommend(Runners::kVendorAmd, QStringLiteral("AMD Radeon RX 7900 XTX"), vram(24), 64 * kGb, all, win11_24h2).runnerId != QLatin1String("sandbar"));
}

// Its release zip holds victory.exe at the root beside its docs: it installs as it is, checked against
// the pinned SHA-256 first.
void TestRunners::sandbarInstallsFromItsZip()
{
    if (QStandardPaths::findExecutable(QStringLiteral("unzip")).isEmpty() && QStandardPaths::findExecutable(QStringLiteral("tar")).isEmpty())
        QSKIP("no unzip or tar to unpack a zip with");
    const QString tree = m_dir.filePath(QStringLiteral("sandbar-zip"));
    for (const QString& name : {QStringLiteral("victory.exe"), QStringLiteral("LICENSE"), QStringLiteral("SOURCE.txt"), QStringLiteral("Play-MyRig.cmd"),
                                QStringLiteral("docs/settings.md"), QStringLiteral("scripts/play-rig.ps1")}) {
        QVERIFY(QDir().mkpath(QFileInfo(QDir(tree).filePath(name)).absolutePath()));
        QFile f(QDir(tree).filePath(name));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write("fixture " + name.toUtf8());
    }
    const QString zip = m_dir.filePath(Runners::find(QStringLiteral("sandbar"))->assetName);
#ifdef Q_OS_WIN
    QVERIFY(run(QStringLiteral("tar"), {QStringLiteral("-a"), QStringLiteral("-c"), QStringLiteral("-f"), zip, QStringLiteral("victory.exe"), QStringLiteral("LICENSE"),
                                      QStringLiteral("SOURCE.txt"), QStringLiteral("Play-MyRig.cmd"), QStringLiteral("docs"), QStringLiteral("scripts")}, tree));
#else
    QVERIFY(run(QStringLiteral("python3"), {QStringLiteral("-c"), QStringLiteral("import shutil,sys; shutil.make_archive(sys.argv[1][:-4], 'zip', sys.argv[2])"), zip, tree}, m_dir.path()));
#endif
    RunnerSpec spec = *Runners::find(QStringLiteral("sandbar"));
    spec.id = QStringLiteral("sandbar-fixture");
    spec.windowsOnly = false;
    spec.assetUrl = QUrl::fromLocalFile(zip).toString();
    // the fixture stands in for every home: its copy on the community mirror would serve the real release
    spec.mirrors.clear();
    {
        // the curated pin is the real release's hash: this fixture is refused, and nothing is installed
        RunnerInstall installer(spec);
        QSignalSpy done(&installer, &RunnerInstall::finished);
        installer.start();
        QVERIFY(done.count() == 1 || done.wait(30000));
        QVERIFY(!done.first().at(0).toBool());
        QVERIFY(done.first().at(1).toString().contains(QStringLiteral("pinned SHA-256")));
        QVERIFY(!QFileInfo::exists(QDir(spec.installDir()).filePath(spec.executable)));
    }
    spec.assetSha256 = sha256(zip);
    RunnerInstall installer(spec);
    QSignalSpy done(&installer, &RunnerInstall::finished);
    installer.start();
    QVERIFY(done.count() == 1 || done.wait(30000));
    QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
    QFile exe(QDir(spec.installDir()).filePath(QStringLiteral("victory.exe")));
    QVERIFY(exe.open(QIODevice::ReadOnly));
    QCOMPARE(exe.readAll(), QByteArray("fixture victory.exe"));
    QVERIFY(QFileInfo::exists(QDir(spec.installDir()).filePath(QStringLiteral("docs/settings.md"))));
    QFile record(QDir(spec.dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(record.open(QIODevice::ReadOnly));
    const auto metadata = QJsonDocument::fromJson(record.readAll()).object();
    QCOMPARE(metadata.value(QStringLiteral("version")).toString(), spec.pinnedVersion());
    QCOMPARE(metadata.value(QStringLiteral("executable")).toString(), QStringLiteral("victory.exe"));
}

// VIctory-NVIDIA's F1 choices (victory-settings.txt in its runner folder) become Darner's before its
// first run, under their new names; a file Darner already has is never replaced.
void TestRunners::darnerCarriesVictoryNvidiaSettings()
{
    QCOMPARE(RunnerSpec::renamedSettings(QStringLiteral("VICTORY_MENU_RES=1440\r\n  VICTORY_TEX_PARK=1\n# VICTORY_NOTE\nOTHER=VICTORY_X\nDARNER_A=2"),
                                         QStringLiteral("VICTORY_"), QStringLiteral("DARNER_")),
             QStringLiteral("DARNER_MENU_RES=1440\r\n  DARNER_TEX_PARK=1\n# VICTORY_NOTE\nOTHER=VICTORY_X\nDARNER_A=2"));

    resetLocations();
    const RunnerSpec* dn = Runners::find(QStringLiteral("darner"));
    QVERIFY(dn);
    const QString from = QDir(Paths::runnerDir(QStringLiteral("victory-nvidia"))).filePath(QStringLiteral("victory-settings.txt"));
    const QString to = QDir(dn->dataDir()).filePath(QStringLiteral("darner-settings.txt"));
    QFile::remove(to);
    const auto tokens = dn->tokens({}, {}, {}, QStringLiteral("lockhart"), 0);

    // nothing to carry: nothing written, and the run goes on
    QFile::remove(from);
    QCOMPARE(dn->writeConfig(tokens), QString());
    QVERIFY(!QFileInfo::exists(to));

    QVERIFY(QDir().mkpath(QFileInfo(from).absolutePath()));
    const QByteArray old("VICTORY_MENU_RES=1440\r\nVICTORY_MENU_DLSS=quality\r\nVICTORY_FRAMEGEN_X=2\r\n");
    {
        QFile f(from);
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write(old);
    }
    QCOMPARE(dn->writeConfig(tokens), QString());
    QFile carried(to);
    QVERIFY(carried.open(QIODevice::ReadOnly));
    QCOMPARE(carried.readAll(), QByteArray("DARNER_MENU_RES=1440\r\nDARNER_MENU_DLSS=quality\r\nDARNER_FRAMEGEN_X=2\r\n"));
    carried.close();

    // the old file stays as it was, and Darner's own file, once there, is its own
    QFile source(from);
    QVERIFY(source.open(QIODevice::ReadOnly));
    QCOMPARE(source.readAll(), old);
    source.close();
    QVERIFY(carried.open(QIODevice::WriteOnly | QIODevice::Truncate));
    carried.write("DARNER_MENU_RES=4k\r\n");
    carried.close();
    QCOMPARE(dn->writeConfig(tokens), QString());
    QVERIFY(carried.open(QIODevice::ReadOnly));
    QCOMPARE(carried.readAll(), QByteArray("DARNER_MENU_RES=4k\r\n"));
    carried.close();
    QFile::remove(from);
    QFile::remove(to);
}

void TestRunners::recommendation()
{
    auto all = [](const QString&) { return true; };
    const QString core; // nothing fits: no runner is recommended, and the reason says to pick one
    auto none = [](const QString&) { return false; };
    const auto vram = [](int gigabytes) { return quint64(gigabytes) * kGb; };
    QCOMPARE(Runners::recommend(Runners::kVendorAmd, QStringLiteral("Radeon RX 7900 XTX"), vram(24), 64 * kGb, all).runnerId, QStringLiteral("victory-7900xtx"));
    QCOMPARE(Runners::recommend(Runners::kVendorAmd, QStringLiteral("Radeon RX 7800 XT"), vram(16), 32 * kGb, all).runnerId, QStringLiteral("victory-dexnom"));
    // Darner took VIctory-NVIDIA's place: it is the NVIDIA pick, and VIctory-NVIDIA comes next only
    // where it is still installable (in the launcher: installed already, since it is replaced)
    const auto nv = Runners::recommend(Runners::kVendorNvidia, QStringLiteral("NVIDIA GPU (sample)"), vram(12), 32 * kGb, all);
    QCOMPARE(nv.runnerId, QStringLiteral("darner"));
    QVERIFY(nv.reason.contains(QStringLiteral("Darner (formerly the TrustNo1 NVIDIA fork) is tuned for NVIDIA RTX")));
    QVERIFY(nv.reason.contains(QStringLiteral("NVIDIA GPU (sample)")));
    auto withoutDarner = [](const QString& id) { return id != QLatin1String("darner"); };
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, {}, vram(12), 32 * kGb, withoutDarner).runnerId, QStringLiteral("victory-nvidia"));
    auto withoutVictoryNvidia = [](const QString& id) { return id != QLatin1String("darner") && id != QLatin1String("victory-nvidia"); };
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, {}, vram(12), 32 * kGb, withoutVictoryNvidia).runnerId, QStringLiteral("kelvaroq"));
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, {}, vram(12), 32 * kGb, none).runnerId, core);
    QCOMPARE(Runners::recommend(Runners::kVendorIntel, QStringLiteral("Arc A770"), vram(8), 32 * kGb, all).runnerId, core);
    QCOMPARE(Runners::recommend(0, {}, 0, 32 * kGb, all).runnerId, core);
    const auto blocked = Runners::recommend(Runners::kVendorAmd, QStringLiteral("Radeon"), vram(16), 64 * kGb, none);
    QCOMPARE(blocked.runnerId, core);
    QVERIFY(blocked.reason.contains(QStringLiteral("AMD")));
    QVERIFY(blocked.reason.contains(QStringLiteral("Runners page")));

    // A GPU with little VRAM is picked by that, not by its vendor: VIctory-LITE declares a 2-6 GB
    // VRAM window and 16 GB of RAM, so it wins over every vendor fork inside it, and nowhere else.
    const auto low = Runners::recommend(Runners::kVendorNvidia, QStringLiteral("GeForce GTX 1650"), vram(4), 16 * kGb, all);
    QCOMPARE(low.runnerId, QStringLiteral("victory-lite"));
    QVERIFY(low.reason.contains(QStringLiteral("Recommended for low-VRAM GPUs")));
    QVERIFY(low.reason.contains(QStringLiteral("GeForce GTX 1650")));
    QVERIFY(low.reason.contains(QStringLiteral("4 GB")));
    QVERIFY(low.reason.contains(QStringLiteral("LITE 4 GB is tuned for a 4 GB VRAM, 16 GB RAM PC")));
    QVERIFY(low.reason.contains(QStringLiteral("needs hardware mesh shaders")));
    QCOMPARE(Runners::recommend(Runners::kVendorAmd, QStringLiteral("Radeon RX 6600"), vram(6), 16 * kGb, all).runnerId, QStringLiteral("victory-lite"));
    // outside the window (more VRAM, less RAM, a card too small to run the title, none reported) the
    // vendor's own fork applies, and a runner that is not installable is not recommended
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, QStringLiteral("GeForce RTX 3060"), vram(8), 16 * kGb, all).runnerId, QStringLiteral("darner"));
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, QStringLiteral("GeForce GTX 1650"), vram(4), 8 * kGb, all).runnerId, QStringLiteral("darner"));
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, QStringLiteral("UHD Graphics 770"), vram(1), 32 * kGb, all).runnerId, QStringLiteral("darner"));
    QCOMPARE(Runners::recommend(Runners::kVendorNvidia, QStringLiteral("GeForce GTX 1650"), 0, 16 * kGb, all).runnerId, QStringLiteral("darner"));
    auto withoutLite = [](const QString& id) { return id != QLatin1String("victory-lite"); };
    QCOMPARE(Runners::recommend(Runners::kVendorAmd, QStringLiteral("Radeon RX 6500 XT"), vram(4), 16 * kGb, withoutLite).runnerId, QStringLiteral("victory-dexnom"));
}

void TestRunners::parsers_data()
{
    QTest::addColumn<QString>("parser");
    QTest::addColumn<QString>("line");
    QTest::addColumn<qint64>("done");
    QTest::addColumn<qint64>("total");
    QTest::newRow("git") << "git" << "Receiving objects:  45% (450/1000), 1.2 MiB" << qint64(450) << qint64(1000);
    QTest::newRow("cargo bar") << "cargo" << "    Building [=====>      ] 120/300: serde" << qint64(120) << qint64(300);
    QTest::newRow("cargo step") << "cargo" << "   Compiling serde v1.0.200" << qint64(-1) << qint64(-1);
    QTest::newRow("kelvaroq check") << "kelvaroq" << "precompile-check 812\r" << qint64(0) << qint64(812);
    QTest::newRow("kelvaroq step") << "kelvaroq" << "precompile 120 812 2" << qint64(120) << qint64(812);
    QTest::newRow("victory shaders") << "victory-shaders" << "4000 shaders in the cache, 12 s" << qint64(4000) << qint64(-1);
    QTest::newRow("victory shaders done") << "victory-shaders" << "41906 shaders in the cache, 3 do not translate, 95 s" << qint64(41906) << qint64(41906);
    QTest::newRow("victory warm header") << "victory-warm" << "9000 pipelines known, 7000 made before (last run), 4 bad; 1996 to make, 16 processes" << qint64(0) << qint64(1996);
    QTest::newRow("victory warm tick") << "victory-warm" << "500 of 1996, 40 s" << qint64(500) << qint64(1996);
    QTest::newRow("dexnom tick") << "victory-dexnom" << "   12 s  2000 shaders" << qint64(2000) << qint64(-1);
    QTest::newRow("dexnom summary") << "victory-dexnom" << "warm         4210 translated, 3 refused; 812 compute pipelines, 0 refused; 0 omitted by ray-tracing mode; 7 s"
                                    << qint64(4210) << qint64(4210);
    // cool_fox, lines as apps/victory/src/translate.rs and warm.rs print them at f4b48ad
    QTest::newRow("coolfox shaders") << "coolfox-shaders" << "4000 shaders in the cache, 12 s" << qint64(4000) << qint64(-1);
    QTest::newRow("coolfox shaders done") << "coolfox-shaders" << "25985 shaders in the cache, 12 do not translate, 340 s" << qint64(25985) << qint64(25985);
    QTest::newRow("coolfox cause") << "coolfox-shaders" << "     12  wave64 lane intrinsic  (e.g. 00ff13a2c4b5d6e7)" << qint64(-1) << qint64(-1);
    QTest::newRow("coolfox warm header") << "victory-warm" << "84012 pipelines known, 0 made before (3f9a0c11d2e4b5a6), 0 bad; 2104 to make, 21 processes" << qint64(0) << qint64(2104);
    QTest::newRow("coolfox warm tick") << "victory-warm" << "1000 of 2104, 61 s" << qint64(1000) << qint64(2104);
    QTest::newRow("coolfox warm failed") << "victory-warm" << "pipeline 17 00ff13a2c4b5d6e7aa: the compiler ended the process" << qint64(-1) << qint64(-1);
    QTest::newRow("coolfox warm made") << "victory-warm"
                                       << "2101 made in 133 s (2 have no host pipeline, 1 ended their process); ms each: median 9.1, p90 30.2, p99 120.0, most 900, sum 40 s"
                                       << qint64(2101) << qint64(-1);
    // Darner's preload, lines as apps/darner/src/translate.rs and warm.rs print them at v2026.12.01.02
    QTest::newRow("darner translating") << "darner-preload" << "25000 shaders in the cache, file 812 of 2410 (33 %, 41 % of bytes), 173 s" << qint64(812) << qint64(2410);
    QTest::newRow("darner translated") << "darner-preload" << "41906 shaders in the cache, 3 do not translate, 95 s" << qint64(-1) << qint64(-1);
    QTest::newRow("darner build header") << "darner-preload"
                                         << "83559 pipelines known, 83559 to warm, named in 2.1 s (12 have no host pipeline here); 21000 made before by what is in them (marks, on RTX), 40 the same as another, 3 bad; 62500 to make, 10 processes"
                                         << qint64(0) << qint64(62500);
    QTest::newRow("darner build tick") << "darner-preload" << "3000 of 62500, 95 s" << qint64(3000) << qint64(62500);
    QTest::newRow("darner library") << "darner-preload" << "into the pipeline library: 5595 pipelines (loading and slow ones), 8 threads" << qint64(0) << qint64(5595);
    QTest::newRow("darner library tick") << "darner-preload" << "1000 of 5595 in the library, 12 s" << qint64(1000) << qint64(5595);
    QTest::newRow("darner made") << "darner-preload"
                                 << "62490 made in 1800 s (8 have no host pipeline, 2 ended their process); ms each: median 9.1, p90 30.2, p99 120.0, most 900, sum 600 s"
                                 << qint64(62490) << qint64(-1);
    QTest::newRow("generic") << "other" << "step 3/9" << qint64(3) << qint64(9);
}

void TestRunners::parsers()
{
    QFETCH(QString, parser);
    QFETCH(QString, line);
    QFETCH(qint64, done);
    QFETCH(qint64, total);
    const auto u = ProgressParsers::parse(parser, line);
    QVERIFY(u.has_value());
    QCOMPARE(u->done, done);
    QCOMPARE(u->total, total);
    QVERIFY(!ProgressParsers::parse(QStringLiteral("kelvaroq"), QStringLiteral("presenting to a window")).has_value());
    // cool_fox gives no total while it translates: the bar stays indeterminate, with an estimate
    QCOMPARE(ProgressParsers::parse(QStringLiteral("coolfox-shaders"), QStringLiteral("4000 shaders in the cache, 12 s"))->estimate, 25985);
    QCOMPARE(ProgressParsers::parse(QStringLiteral("coolfox-shaders"), QStringLiteral("25985 shaders in the cache, 12 do not translate, 340 s"))->estimate, -1);
    QCOMPARE(ProgressParsers::parse(QStringLiteral("coolfox-shaders"), QStringLiteral("     12  wave64 lane intrinsic  (e.g. 00ff13a2c4b5d6e7)"))->detail,
             QStringLiteral("12 do not translate: wave64 lane intrinsic"));
    QCOMPARE(ProgressParsers::parse(QStringLiteral("darner-preload"), QStringLiteral("3000 of 62500, 95 s"))->phase, QStringLiteral("Building pipelines"));
    QCOMPARE(ProgressParsers::parse(QStringLiteral("darner-preload"), QStringLiteral("1000 of 5595 in the library, 12 s"))->phase, QStringLiteral("Storing pipelines for loading"));
    QVERIFY(!ProgressParsers::parse(QStringLiteral("darner-preload"), QStringLiteral("Preloading shaders: every shader of the title is translated")).has_value());
    QCOMPARE(ProgressParsers::parse(QStringLiteral("victory-warm"), QStringLiteral("2101 made in 133 s (2 have no host pipeline, 1 ended their process); ms each: median 9.1, p90 30.2, p99 120.0, most 900, sum 40 s"))->failed, 3);
}

void TestRunners::installsStandaloneExecutable()
{
    const QString asset = m_dir.filePath(QStringLiteral("standalone.exe"));
    QFile payload(asset);
    QVERIFY(payload.open(QIODevice::WriteOnly));
    const QByteArray bytes("fixture, not a real executable");
    QCOMPARE(payload.write(bytes), bytes.size());
    payload.close();

    RunnerSpec spec = *Runners::find(QStringLiteral("victory-nvidia"));
    spec.id = QStringLiteral("standalone-fixture");
    spec.runtimeFile.clear();
    spec.runtimeFetchArgs.clear();
    spec.runtimeHint.clear();
    spec.assetName = spec.executable = QStringLiteral("standalone.exe");
    spec.assetUrl = QUrl::fromLocalFile(asset).toString();
    spec.assetSha256 = QString(64, QLatin1Char('0'));
    {
        RunnerInstall installer(spec);
        QSignalSpy done(&installer, &RunnerInstall::finished);
        installer.start();
        QVERIFY(done.count() == 1 || done.wait(30000));
        QVERIFY(!done.first().at(0).toBool());
        QVERIFY(done.first().at(1).toString().contains(QStringLiteral("pinned SHA-256")));
        QVERIFY(!QFileInfo::exists(spec.installDir()));
    }
    spec.assetSha256 = sha256(asset);
    RunnerInstall installer(spec);
    QSignalSpy done(&installer, &RunnerInstall::finished);
    installer.start();
    QVERIFY(done.count() == 1 || done.wait(30000));
    QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
    QFile installed(QDir(spec.installDir()).filePath(spec.executable));
    QVERIFY(installed.open(QIODevice::ReadOnly));
    QCOMPARE(installed.readAll(), bytes);
    QFile record(QDir(spec.dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(record.open(QIODevice::ReadOnly));
    const auto metadata = QJsonDocument::fromJson(record.readAll()).object();
    QCOMPARE(metadata.value(QStringLiteral("executable")).toString(), spec.executable);
    QCOMPARE(metadata.value(QStringLiteral("version")).toString(), spec.releaseTag);
}

// A runner rebuilt from source or reinstalled replaces its program folder, but the Direct3D 12 runtime
// the user placed beside the program is theirs to keep: a reinstall must not send Windows 10 users back
// to the same missing-file refusal.
// The same carry-over for a runner rebuilt into another Runners folder: the old folder is deleted in
// the background once the new copy installs, so the runtime is copied across before that happens.
void TestRunners::copyPlacedRuntimeCoversARebuildElsewhere()
{
    RunnerSpec spec = *Runners::find(QStringLiteral("victory-nvidia"));
    spec.id = QStringLiteral("carry-runtime-fixture");
    spec.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    const QString oldDir = m_dir.filePath(QStringLiteral("carry-old"));
    const QString placed = QDir(oldDir).filePath(spec.runtimeFile);
    QVERIFY(QDir().mkpath(QFileInfo(placed).path()));
    QFile dll(placed);
    QVERIFY(dll.open(QIODevice::WriteOnly));
    dll.write("a stand-in, not Microsoft's file");
    dll.close();

    QVERIFY(QDir().mkpath(spec.installDir()));
    RunnerInstall::copyPlacedRuntime(spec, oldDir);
    const QString carried = QDir(spec.installDir()).filePath(spec.runtimeFile);
    QVERIFY(QFileInfo::exists(carried));
    QVERIFY(QFileInfo::exists(placed)); // a copy: the old program folder keeps its own for a rollback
    QVERIFY(!QFileInfo::exists(QDir(spec.installDir()).filePath(QStringLiteral("D3D12.part")))); // nothing half-copied

    // a copy that ships its own file keeps it, and the old folder stays as it was
    QVERIFY(QFile::remove(carried));
    QFile shipped(carried);
    QVERIFY(shipped.open(QIODevice::WriteOnly));
    shipped.write("the file the new build ships");
    shipped.close();
    QVERIFY(QDir().mkpath(QFileInfo(placed).path()));
    QFile old(placed);
    QVERIFY(old.open(QIODevice::WriteOnly));
    old.write("the file the old copy had");
    old.close();
    RunnerInstall::copyPlacedRuntime(spec, oldDir);
    QVERIFY(QFileInfo::exists(carried));
    QVERIFY(QFileInfo::exists(placed));
    QDir(spec.dataDir()).removeRecursively();
}

void TestRunners::ensurePlacedRuntimeRestoresFromRollbackCopy()
{
    // Warm-up and launch refuse on Windows 10 without the runtime, so the heal runs first.
    const QByteArray oldBuild = qgetenv("XSEMU_WINDOWS_BUILD");
    const auto restoreBuild = qScopeGuard([&] {
        if (oldBuild.isEmpty())
            qunsetenv("XSEMU_WINDOWS_BUILD");
        else
            qputenv("XSEMU_WINDOWS_BUILD", oldBuild);
    });
    qputenv("XSEMU_WINDOWS_BUILD", "19045");

    RunnerSpec spec = *Runners::find(QStringLiteral("victory-nvidia"));
    spec.id = QStringLiteral("ensure-runtime-fixture");
    spec.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    const QString placed = QDir(spec.installDir()).filePath(spec.runtimeFile);
    // an update from before the carry: the installed copy lost the runtime, while the kept
    // rollback copy still has it
    const QString kept = QDir(spec.installDir() + QStringLiteral(".old")).filePath(spec.runtimeFile);
    QVERIFY(QDir().mkpath(QFileInfo(kept).path()));
    QFile dll(kept);
    QVERIFY(dll.open(QIODevice::WriteOnly));
    dll.write("a stand-in, not Microsoft's file");
    dll.close();
    QVERIFY(QDir().mkpath(spec.installDir()));
    QVERIFY(!QFileInfo::exists(placed));

    QVERIFY(RunnerInstall::ensurePlacedRuntime(spec));
    QVERIFY(QFileInfo::exists(placed));
    QVERIFY(QFileInfo::exists(kept)); // the kept copy stays for a rollback

    // already in place: nothing to do; nowhere to copy from: false
    QVERIFY(RunnerInstall::ensurePlacedRuntime(spec));
    QVERIFY(QFile::remove(placed));
    QDir(spec.installDir() + QStringLiteral(".old")).removeRecursively();
    QVERIFY(!RunnerInstall::ensurePlacedRuntime(spec));
    QDir(spec.dataDir()).removeRecursively();
}

void TestRunners::reinstallKeepsPlacedRuntime()
{
    const QString asset = m_dir.filePath(QStringLiteral("keep-runtime.exe"));
    QFile payload(asset);
    QVERIFY(payload.open(QIODevice::WriteOnly));
    QCOMPARE(payload.write("fixture, not a real executable"), 30);
    payload.close();

    RunnerSpec spec = *Runners::find(QStringLiteral("victory-nvidia"));
    spec.id = QStringLiteral("keep-runtime-fixture");
    spec.assetName = spec.executable = QStringLiteral("keep-runtime.exe");
    spec.assetUrl = QUrl::fromLocalFile(asset).toString();
    spec.assetSha256 = sha256(asset);
    spec.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    spec.runtimeFetchArgs.clear();

    const QString placed = QDir(spec.installDir()).filePath(spec.runtimeFile);
    for (int pass = 0; pass < 2; ++pass) {
        RunnerInstall installer(spec);
        QSignalSpy done(&installer, &RunnerInstall::finished);
        installer.start();
        QVERIFY(done.count() == 1 || done.wait(30000));
        QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
        if (pass == 0) {
            QVERIFY(QDir().mkpath(QFileInfo(placed).path()));
            QFile dll(placed);
            QVERIFY(dll.open(QIODevice::WriteOnly));
            dll.write("a stand-in, not Microsoft's file");
            dll.close();
        }
    }
    QVERIFY(QFileInfo::exists(placed));
    QVERIFY(QFileInfo::exists(QDir(spec.installDir()).filePath(spec.executable)));
    // the replaced copy is kept for a rollback, with a copy of the runtime too
    QVERIFY(QFileInfo::exists(QDir(spec.installDir() + QStringLiteral(".old")).filePath(spec.runtimeFile)));
}

#ifdef Q_OS_LINUX
void TestRunners::rejectsDownloadWriteFailure()
{
    const QString asset = m_dir.filePath(QStringLiteral("write-failure.zip"));
    QFile payload(asset);
    QVERIFY(payload.open(QIODevice::WriteOnly));
    QCOMPARE(payload.write("fixture"), 7);
    payload.close();

    RunnerSpec spec = *Runners::find(QStringLiteral("kelvaroq"));
    spec.id = QStringLiteral("write-failure-fixture");
    spec.assetName = QStringLiteral("write-failure.zip");
    spec.assetUrl = QUrl::fromLocalFile(asset).toString();
    spec.assetSha256 = sha256(asset);
    const QDir downloads(QDir(Paths::runnerDir(spec.id)).filePath(QStringLiteral("download")));
    QVERIFY(QDir().mkpath(downloads.path()));
    QVERIFY(QFile::link(QStringLiteral("/dev/full"), downloads.filePath(spec.assetName + QStringLiteral(".part"))));

    RunnerInstall installer(spec);
    QSignalSpy done(&installer, &RunnerInstall::finished);
    installer.start();
    QVERIFY(done.count() == 1 || done.wait(30000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(done.first().at(1).toString().startsWith(QStringLiteral("Cannot write")));
    QVERIFY(!downloads.exists(spec.assetName));
    QVERIFY(!QFileInfo::exists(spec.installDir()));
}
#endif

void TestRunners::installsReleaseAsset()
{
    if (!QFileInfo::exists(m_zip))
        QSKIP("no zip tool on this machine");
    RunnerManager m;
    const QString id = QStringLiteral("kelvaroq");
    QCOMPARE(m.status(id).state, RunnerManager::State::NotInstalled);
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(m.install(id, &error), qPrintable(error));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installing);
    QVERIFY(!m.install(QStringLiteral("victory-7900xtx"), &error)); // one install at a time
    QVERIFY(done.wait(30000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    const RunnerManager::Status s = m.status(id);
    QCOMPARE(s.state, RunnerManager::State::Installed);
    QCOMPARE(s.installedVersion, QStringLiteral("v1.0"));
    QVERIFY(QFileInfo::exists(s.executable));
    QVERIFY(m.isRunnable(id));
    QVERIFY(!QFileInfo::exists(QDir(Paths::runnerDir(id)).filePath(QStringLiteral("staging"))));

    // an older install record against the curated pin offers the update
    QFile rec(QDir(Paths::runnerDir(id)).filePath(QStringLiteral("runner.json")));
    QVERIFY(rec.open(QIODevice::ReadOnly));
    QJsonObject o = QJsonDocument::fromJson(rec.readAll()).object();
    rec.close();
    o.insert(QStringLiteral("version"), QStringLiteral("v0.9"));
    QVERIFY(rec.open(QIODevice::WriteOnly | QIODevice::Truncate));
    rec.write(QJsonDocument(o).toJson());
    rec.close();
    QCOMPARE(m.status(id).state, RunnerManager::State::UpdateAvailable);

    QSignalSpy gone(&m, &RunnerManager::uninstalled);
    QVERIFY(m.uninstall(id, &error));
    QVERIFY(gone.wait(10000));
    QVERIFY(gone.first().at(1).toBool());
    QCOMPARE(m.status(id).state, RunnerManager::State::NotInstalled);
}

void TestRunners::cancellingLeavesNoFailure()
{
    if (!QFileInfo::exists(m_zip))
        QSKIP("no zip tool on this machine");
    RunnerManager m;
    const QString id = QStringLiteral("kelvaroq");
    const QDir dir(Paths::runnerDir(id));
    QCOMPARE(m.status(id).state, RunnerManager::State::NotInstalled);
    for (int round = 0; round < 2; ++round) {
        QSignalSpy done(&m, &RunnerManager::installFinished);
        QString error;
        QVERIFY2(m.install(id, &error), qPrintable(error));
        QCOMPARE(m.status(id).state, RunnerManager::State::Installing);
        m.cancel();
        QVERIFY(done.count() == 1 || done.wait(10000));
        QVERIFY(!done.first().at(1).toBool());
        QCOMPARE(done.first().at(2).toString(), QStringLiteral("Cancelled."));
        // stopped, not failed: not installed, no reason to show, and nothing remembered for a restart
        const RunnerManager::Status s = m.status(id);
        QCOMPARE(s.state, RunnerManager::State::NotInstalled);
        QVERIFY2(s.error.isEmpty(), qPrintable(s.error));
        QVERIFY(!QFileInfo::exists(RunnerInstall::failurePath(id)));
        QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("staging"))));
        QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("runner.json"))));
        // and another attempt starts at once: cancelling does not keep the manager busy
        QVERIFY(m.busyId().isEmpty());
    }

    // the runner still installs normally afterwards
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(m.install(id, &error), qPrintable(error));
    QVERIFY(done.wait(30000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QSignalSpy gone(&m, &RunnerManager::uninstalled);
    QVERIFY(m.uninstall(id, &error));
    QVERIFY(gone.wait(10000));
    QVERIFY(gone.first().at(1).toBool());
}

void TestRunners::aFailedDownloadIsRetried()
{
    // a source that is not there: every attempt fails, and the last one fails the install
    RunnerSpec spec = *Runners::find(QStringLiteral("kelvaroq"));
    spec.id = QStringLiteral("kelvaroq-retried");
    spec.assetUrl = QUrl::fromLocalFile(m_dir.filePath(QStringLiteral("missing.zip"))).toString();
    RunnerInstall install(spec);
    QSignalSpy finished(&install, &RunnerInstall::finished);
    install.start();
    QVERIFY(finished.wait(30000));
    QVERIFY(!finished.first().at(0).toBool());
    QVERIFY2(finished.first().at(1).toString().contains(QStringLiteral("failed")), qPrintable(finished.first().at(1).toString()));
    QFile log(RunnerInstall::logPath(spec.id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    const QString text = QString::fromUtf8(log.readAll());
    QCOMPARE(text.count(QStringLiteral("GET ") + spec.downloadUrl()), RunnerInstall::kDownloadAttempts);
    QCOMPARE(text.count(QStringLiteral("trying again")), RunnerInstall::kDownloadAttempts - 1);
    QVERIFY(!QFileInfo::exists(spec.installDir()));
}

// The runner's own home failing hands the download to each mirror in turn; a mirror whose bytes are not
// the pinned ones is refused like any other source, and the install record names who served the copy.
void TestRunners::aDownloadFallsBackToEachMirrorAndRecordsWhoServedIt()
{
    const QByteArray bytes("MZ the pinned program\n");
    const QString right = m_dir.filePath(QStringLiteral("mirror-right.exe"));
    const QString wrong = m_dir.filePath(QStringLiteral("mirror-wrong.exe"));
    for (const auto& [path, content] : {std::pair{right, bytes}, std::pair{wrong, QByteArray("MZ someone else's program\n")}}) {
        QFile f(path);
        QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate));
        f.write(content);
    }
    RunnerSpec spec = *Runners::find(QStringLiteral("victory-nvidia"));
    spec.id = QStringLiteral("mirrored-fixture");
    spec.runtimeFile.clear();
    spec.runtimeFetchArgs.clear();
    spec.runtimeHint.clear();
    spec.assetName = spec.executable = QStringLiteral("mirrored.exe");
    spec.assetSha256 = sha256(right);
    spec.assetUrl = QUrl::fromLocalFile(m_dir.filePath(QStringLiteral("gone.exe"))).toString();
    spec.mirrors = {RunnerSpec::Mirror{{}, {}, QUrl::fromLocalFile(wrong).toString()}, RunnerSpec::Mirror{{}, {}, QUrl::fromLocalFile(right).toString()}};
    {
        RunnerInstall installer(spec);
        QSignalSpy done(&installer, &RunnerInstall::finished);
        installer.start();
        QVERIFY(done.count() == 1 || done.wait(30000));
        QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
    }
    QFile installed(QDir(spec.installDir()).filePath(spec.executable));
    QVERIFY(installed.open(QIODevice::ReadOnly));
    QCOMPARE(installed.readAll(), bytes);
    QFile record(QDir(spec.dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(record.open(QIODevice::ReadOnly));
    QCOMPARE(QJsonDocument::fromJson(record.readAll()).object().value(QStringLiteral("source")).toString(), QUrl::fromLocalFile(right).toString());
    QFile log(RunnerInstall::logPath(spec.id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    const QString text = QString::fromUtf8(log.readAll());
    const QStringList urls = spec.downloadUrls();
    QCOMPARE(urls.size(), 3);
    // in order: the home (every attempt), the mirror with the wrong bytes (once), the right one
    QVERIFY(text.indexOf(QStringLiteral("GET ") + urls.at(0)) < text.indexOf(QStringLiteral("GET ") + urls.at(1)));
    QVERIFY(text.indexOf(QStringLiteral("GET ") + urls.at(1)) < text.indexOf(QStringLiteral("GET ") + urls.at(2)));
    QCOMPARE(text.count(QStringLiteral("GET ") + urls.at(1)), 1);
    QVERIFY2(text.contains(QStringLiteral("did not match the pinned SHA-256")), qPrintable(text));
    QFile::remove(QDir(spec.dataDir()).filePath(QStringLiteral("runner.json")));
    QDir(spec.installDir()).removeRecursively();

    // when no home serves the pinned bytes, the install fails with each one's reason and installs nothing
    spec.id = QStringLiteral("mirrored-fixture-none");
    spec.mirrors = {RunnerSpec::Mirror{{}, {}, QUrl::fromLocalFile(wrong).toString()}};
    RunnerInstall installer(spec);
    QSignalSpy done(&installer, &RunnerInstall::finished);
    installer.start();
    QVERIFY(done.count() == 1 || done.wait(30000));
    QVERIFY(!done.first().at(0).toBool());
    const QString why = done.first().at(1).toString();
    QVERIFY2(why.startsWith(QStringLiteral("No source gave")) && why.contains(QStringLiteral("pinned SHA-256")), qPrintable(why));
    QVERIFY(!QFileInfo::exists(spec.installDir()));
}

// A server that answered "not here" (404, 451) answers the same a second later: the next home is tried
// at once. A 5xx or a dropped connection is worth the retries.
void TestRunners::aRefusedDownloadIsNotRetriedButAFailingServerIs()
{
    QTcpServer server;
    QVERIFY(server.listen(QHostAddress::LocalHost));
    int status = 451;
    int requests = 0;
    connect(&server, &QTcpServer::newConnection, &server, [&] {
        while (QTcpSocket* socket = server.nextPendingConnection()) {
            connect(socket, &QTcpSocket::readyRead, socket, [&, socket] {
                if (!socket->readAll().contains("\r\n\r\n"))
                    return;
                ++requests;
                socket->write("HTTP/1.1 " + QByteArray::number(status) + " X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket->disconnectFromHost();
            });
            connect(socket, &QTcpSocket::disconnected, socket, &QObject::deleteLater);
        }
    });
    RunnerSpec spec = *Runners::find(QStringLiteral("kelvaroq"));
    spec.mirrors.clear();
    spec.assetUrl = QStringLiteral("http://127.0.0.1:%1/{tag}/k.zip").arg(server.serverPort());
    for (const auto& [code, attempts] : {std::pair{451, 1}, std::pair{404, 1}, std::pair{503, RunnerInstall::kDownloadAttempts}}) {
        status = code;
        requests = 0;
        spec.id = QStringLiteral("refused-%1").arg(code);
        RunnerInstall install(spec);
        QSignalSpy finished(&install, &RunnerInstall::finished);
        install.start();
        QVERIFY(finished.wait(30000));
        QVERIFY(!finished.first().at(0).toBool());
        QCOMPARE(requests, attempts);
    }
}

void TestRunners::rejectsWrongHash()
{
    if (!QFileInfo::exists(m_zip))
        QSKIP("no zip tool on this machine");
    RunnerManager m;
    const QString id = QStringLiteral("victory-7900xtx");
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QVERIFY(m.install(id));
    QVERIFY(done.wait(30000));
    QVERIFY(!done.first().at(1).toBool());
    QVERIFY(done.first().at(2).toString().contains(QStringLiteral("SHA-256")));
    const RunnerManager::Status s = m.status(id);
    QCOMPARE(s.state, RunnerManager::State::Failed);
    QVERIFY(s.executable.isEmpty());
    QVERIFY(!QFileInfo::exists(Runners::find(id)->installDir()));
    QVERIFY(QFileInfo::exists(m.installLogPath(id)));
    // a download whose bytes are not the pinned ones is not retried: the SHA-256 is the answer
    QFile log(m.installLogPath(id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    QCOMPARE(QString::fromUtf8(log.readAll()).count(QStringLiteral("GET ")), 1);

    // a restart still says Failed, with the reason, never Not installed
    RunnerManager restarted;
    QCOMPARE(restarted.status(id).state, RunnerManager::State::Failed);
    QVERIFY(restarted.status(id).error.contains(QStringLiteral("SHA-256")));
}

void TestRunners::buildsFromSource()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    RunnerManager m;
    const QString id = QStringLiteral("victory-dexnom");
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QVERIFY(m.install(id));
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    const RunnerManager::Status s = m.status(id);
    QCOMPARE(s.state, RunnerManager::State::Installed);
    QCOMPARE(s.installedVersion, m_commit.left(7));
    QCOMPARE(QDir::cleanPath(QFileInfo(s.executable).absolutePath()), QDir::cleanPath(Runners::find(id)->installDir()));
    QVERIFY(QFileInfo(s.executable).size() > 0);
}

RunnerSpec TestRunners::archiveRunner(const QString& id, const QString& sha256) const
{
    RunnerSpec spec = *Runners::find(id);
    spec.assetUrl = QUrl::fromLocalFile(m_sourceZip).toString();
    spec.assetSha256 = sha256;
    spec.toolchains.clear();
    spec.buildSteps = {{QStringLiteral("cmake"), QStringLiteral("-E"), QStringLiteral("copy"), QStringLiteral("README"), QStringLiteral("{targetDir}/runner.txt")}};
    spec.artifacts = {{QStringLiteral("runner.txt"), QStringLiteral("runner.txt")}};
    spec.executable = QStringLiteral("runner.txt");
    return spec;
}

// A source archive is downloaded, checked against its SHA-256, unpacked afresh and built in its root.
void TestRunners::buildsFromSourceArchive()
{
    if (!QFileInfo::exists(m_sourceZip))
        QSKIP("no zip tool on this machine");
    const RunnerSpec spec = archiveRunner(QStringLiteral("whiplash-amd"), sha256(m_sourceZip));
    // a file a previous build left in the source folder does not survive the next unpack
    QVERIFY(QDir().mkpath(spec.checkoutDir()));
    QFile stale(QDir(spec.checkoutDir()).filePath(QStringLiteral("stale.rs")));
    QVERIFY(stale.open(QIODevice::WriteOnly));
    stale.close();
    RunnerInstall install(spec);
    QSignalSpy done(&install, &RunnerInstall::finished);
    install.start();
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(0).toBool(), qPrintable(done.first().at(1).toString()));
    const QFileInfo readme(QDir(spec.checkoutDir()).filePath(QStringLiteral("README")));
    QVERIFY(readme.exists());
    // dated when unpacked, not 2020 as in the archive, so cargo rebuilds an older archive's crates
    QVERIFY(readme.lastModified().secsTo(QDateTime::currentDateTime()) < 3600);
    QVERIFY(!QFileInfo::exists(stale.fileName()));
    QFile built(QDir(spec.installDir()).filePath(QStringLiteral("runner.txt")));
    QVERIFY(built.open(QIODevice::ReadOnly));
    QCOMPARE(built.readAll(), QByteArray("runner source from an archive\n"));
    RunnerManager m;
    QCOMPARE(m.status(spec.id).installedVersion, spec.pinnedVersion());
}

// An archive whose bytes are not the pinned ones is deleted before anything is unpacked or built.
void TestRunners::refusesSourceArchiveWithWrongHash()
{
    if (!QFileInfo::exists(m_sourceZip))
        QSKIP("no zip tool on this machine");
    const RunnerSpec spec = archiveRunner(QStringLiteral("whiplash-nvidia"), QString(64, QLatin1Char('b')));
    RunnerInstall install(spec);
    QSignalSpy done(&install, &RunnerInstall::finished);
    install.start();
    QVERIFY(done.wait(30000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY2(done.first().at(1).toString().contains(QStringLiteral("SHA-256")), qPrintable(done.first().at(1).toString()));
    QVERIFY(!QFileInfo::exists(QDir(spec.dataDir()).filePath(QStringLiteral("download/") + spec.assetName)));
    QVERIFY(!QFileInfo::exists(QDir(spec.dataDir()).filePath(QStringLiteral("download/") + spec.assetName + QStringLiteral(".part"))));
    QVERIFY(!QFileInfo::exists(QDir(spec.checkoutDir()).filePath(QStringLiteral("README"))));
    QVERIFY(!QFileInfo::exists(QDir(spec.targetDir()).filePath(QStringLiteral("runner.txt"))));
    QVERIFY(!QFileInfo::exists(spec.installDir()));
    QFile log(RunnerInstall::logPath(spec.id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    const QString text = QString::fromUtf8(log.readAll());
    QCOMPARE(text.count(QStringLiteral("GET ")), 1);
    QVERIFY2(!text.contains(QStringLiteral("== Unpacking")) && !text.contains(QStringLiteral("== Building")), qPrintable(text));
    QCOMPARE(RunnerManager().status(spec.id).state, RunnerManager::State::Failed);
}

void TestRunners::fetchFallsBackAndChecksIds()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    resetLocations();
    const QString id = QStringLiteral("coolfox");
    const RunnerSpec* spec = Runners::find(id);
    QCOMPARE(spec->fetchUrls().size(), 3);
    RunnerManager m;
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(m.install(id, &error), qPrintable(error));
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QFile log(m.installLogPath(id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    const QString text = QString::fromUtf8(log.readAll());
    // the first source is gone, the second has another commit and is refused, the third is the pin
    QVERIFY2(text.contains(QStringLiteral("Could not fetch from ") + spec->fetchUrls().at(0)), qPrintable(text));
    QVERIFY2(text.contains(QStringLiteral("Refused %1: it has commit ").arg(spec->fetchUrls().at(1))), qPrintable(text));
    QVERIFY2(!text.contains(QStringLiteral("Refused ") + spec->fetchUrls().at(2)), qPrintable(text));
    QProcess head;
    head.setWorkingDirectory(spec->checkoutDir());
    head.start(QStringLiteral("git"), {QStringLiteral("rev-parse"), QStringLiteral("HEAD"), QStringLiteral("HEAD^{tree}")});
    QVERIFY(head.waitForFinished());
    QCOMPARE(QString::fromLatin1(head.readAllStandardOutput()).simplified().split(QLatin1Char(' ')), (QStringList{m_commit, m_tree}));

    // the pinned commit with a tree other than the pinned one is refused at every source
    RunnerSpec wrongTree = *spec;
    wrongTree.id = QStringLiteral("coolfox-wrong-tree");
    wrongTree.tree = QString(40, QLatin1Char('e'));
    RunnerInstall install(wrongTree);
    QSignalSpy finished(&install, &RunnerInstall::finished);
    install.start();
    QVERIFY(finished.wait(60000));
    QVERIFY(!finished.first().at(0).toBool());
    const QString why = finished.first().at(1).toString();
    QVERIFY2(why.startsWith(QStringLiteral("No source had cool_fox (codec_d) %1").arg(m_commit.left(7))), qPrintable(why));
    QVERIFY2(why.contains(QStringLiteral("has tree %1, not %2").arg(m_tree, wrongTree.tree)), qPrintable(why));
    QVERIFY(!QFileInfo::exists(wrongTree.installDir()));
}

QTEST_GUILESS_MAIN(TestRunners)
void TestRunners::stepProgramsUseTheStepsPath()
{
    // a cargo the install bootstrapped is on the step's PATH only, never on the launcher's
    QTemporaryDir dir;
    const QString bin = QDir(dir.path()).filePath(QStringLiteral("cargo/bin"));
    QVERIFY(QDir().mkpath(bin));
#ifdef Q_OS_WIN
    const QString cargo = QDir(bin).filePath(QStringLiteral("xsemu-test-cargo.exe"));
#else
    const QString cargo = QDir(bin).filePath(QStringLiteral("xsemu-test-cargo"));
#endif
    QFile f(cargo);
    QVERIFY(f.open(QIODevice::WriteOnly));
    f.write("#!/bin/sh\n");
    f.close();
    f.setPermissions(f.permissions() | QFileDevice::ExeOwner);
    QProcessEnvironment env;
    env.insert(QStringLiteral("PATH"), QDir::toNativeSeparators(bin));
    QCOMPARE(QFileInfo(RunnerInstall::resolveProgram(QStringLiteral("xsemu-test-cargo"), env)).canonicalFilePath(), QFileInfo(cargo).canonicalFilePath());
    QCOMPARE(RunnerInstall::resolveProgram(QStringLiteral("xsemu-test-missing"), env), QStringLiteral("xsemu-test-missing"));
    QCOMPARE(RunnerInstall::resolveProgram(cargo, {}), cargo);
}

void TestRunners::resetLocations()
{
    Paths::setRunnersFolder({});
    Paths::setRunnerLocations({});
}

void TestRunners::ensureBuilt(RunnerManager& m, const QString& id)
{
    if (m.status(id).state == RunnerManager::State::Installed)
        return;
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(m.install(id, &error), qPrintable(error));
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
}

void TestRunners::locationPersistsAcrossRestarts()
{
    QTemporaryDir dir;
    const QString ini = dir.filePath(QStringLiteral("settings.ini"));
    const QString elsewhere = dir.filePath(QStringLiteral("D/Games"));
    const QString id = QStringLiteral("victory-7900xtx");
    {
        AppSettings settings(ini);
        RunnerManager m;
        m.setSettings(&settings);
        QCOMPARE(m.location(id), Paths::runnersDir());
        QSignalSpy moved(&m, &RunnerManager::relocated); // its failed install's log and record come along
        QString error;
        QVERIFY2(m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error), qPrintable(error));
        QVERIFY(moved.count() == 1 || moved.wait(30000));
        QVERIFY2(moved.first().at(1).toBool(), qPrintable(moved.first().at(2).toString()));
        QCOMPARE(Paths::runnerDir(id), QDir(elsewhere).filePath(id));
        QCOMPARE(m.status(id).state, RunnerManager::State::Failed);
    }
    resetLocations();
    QCOMPARE(Paths::runnerDir(id), QDir(Paths::runnersDir()).filePath(id));

    AppSettings settings(ini);
    RunnerManager m;
    m.setSettings(&settings);
    QCOMPARE(m.location(id), QDir::cleanPath(elsewhere));
    const RunnerSpec* spec = Runners::find(id);
    QCOMPARE(spec->dataDir(), QDir(elsewhere).filePath(id));
    QCOMPARE(spec->installDir(), QDir(elsewhere).filePath(id + QStringLiteral("/app")));
    QCOMPARE(m.status(id).state, RunnerManager::State::Failed);
    QSignalSpy moved(&m, &RunnerManager::relocated);
    QVERIFY(m.relocate(id, Paths::runnersDir(), RunnerManager::Relocation::Move));
    QVERIFY(moved.count() == 1 || moved.wait(30000));
    QVERIFY(settings.runnerLocations().isEmpty()); // back in the Runners folder: nothing to remember
    resetLocations();
}

void TestRunners::moveKeepsTheInstall()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    QTemporaryDir dir;
    const QString ini = dir.filePath(QStringLiteral("settings.ini"));
    const QString elsewhere = dir.filePath(QStringLiteral("E/runners"));
    const QString id = QStringLiteral("victory-dexnom");
    const RunnerSpec* spec = Runners::find(id);
    {
        AppSettings settings(ini);
        RunnerManager m;
        m.setSettings(&settings);
        ensureBuilt(m, id);
        const QString oldDir = spec->dataDir();
        QSignalSpy moved(&m, &RunnerManager::relocated);
        QString error;
        QVERIFY2(m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error), qPrintable(error));
        QVERIFY(moved.count() == 1 || moved.wait(30000));
        QVERIFY2(moved.first().at(1).toBool(), qPrintable(moved.first().at(2).toString()));

        const RunnerManager::Status s = m.status(id);
        QCOMPARE(s.state, RunnerManager::State::Installed);
        QCOMPARE(s.installedVersion, m_commit.left(7));
        QCOMPARE(s.executable, QDir(elsewhere).filePath(id + QStringLiteral("/bin/runner.tar")));
        QVERIFY(QFileInfo(s.executable).size() > 0);
        QVERIFY(m.isRunnable(id));
        QVERIFY(!QFileInfo::exists(oldDir));
        QVERIFY(QFileInfo::exists(QDir(elsewhere).filePath(id + QStringLiteral("/s/README"))));

        // what a launch gets: every token and the cache follow the new folder
        const auto tokens = spec->tokens(QStringLiteral("/g"), QStringLiteral("/g/Game.exe"), QStringLiteral("T"), QStringLiteral("lockhart"), 0);
        const auto token = [&tokens](const char* name) {
            for (const auto& [k, v] : tokens)
                if (k == QLatin1String(name))
                    return QDir::fromNativeSeparators(v);
            return QString();
        };
        QCOMPARE(token("runnerDir"), QDir(elsewhere).filePath(id));
        QCOMPARE(token("installDir"), QDir(elsewhere).filePath(id + QStringLiteral("/bin")));
        QCOMPARE(RunnerSpec::expand(QStringLiteral("{runnerDir}/data/victory.toml"), tokens), QDir::toNativeSeparators(QDir(elsewhere).filePath(id)) + QStringLiteral("/data/victory.toml"));
        QCOMPARE(QDir::fromNativeSeparators(spec->resolvedCacheDir()), QDir(elsewhere).filePath(id + QStringLiteral("/cache")));
        QCOMPARE(QDir::fromNativeSeparators(m.cachePath(id)), QDir(elsewhere).filePath(id + QStringLiteral("/cache")));
    }
    resetLocations();

    // a restart: the install is found where it went
    AppSettings settings(ini);
    RunnerManager m;
    m.setSettings(&settings);
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QCOMPARE(m.status(id).executable, QDir(elsewhere).filePath(id + QStringLiteral("/bin/runner.tar")));

    // and back, so the tests after this one find it in the Runners folder
    QSignalSpy moved(&m, &RunnerManager::relocated);
    QVERIFY(m.relocate(id, Paths::runnersDir(), RunnerManager::Relocation::Move));
    QVERIFY(moved.count() == 1 || moved.wait(30000));
    QVERIFY(moved.first().at(1).toBool());
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    resetLocations();
}

void TestRunners::moveCopiesAcrossDrives()
{
    QTemporaryDir dir;
    const QString from = dir.filePath(QStringLiteral("C/runners/victory-dexnom"));
    const QString to = dir.filePath(QStringLiteral("D/runners/victory-dexnom"));
    QVERIFY(QDir().mkpath(from + QStringLiteral("/bin")));
    QVERIFY(QDir().mkpath(from + QStringLiteral("/t/x86_64-pc-windows-msvc/release")));
    QVERIFY(QDir().mkpath(from + QStringLiteral("/t/release/incremental"))); // empty folders come along too
    for (const auto& [path, size] : {qMakePair(QStringLiteral("bin/victory.exe"), 4096), qMakePair(QStringLiteral("runner.json"), 120),
                                     qMakePair(QStringLiteral("t/x86_64-pc-windows-msvc/release/victory-warm.exe"), 70000)}) {
        QFile f(QDir(from).filePath(path));
        QVERIFY(f.open(QIODevice::WriteOnly));
        f.write(QByteArray(size, 'x'));
    }
    qint64 last = -1;
    qint64 total = -1;
    QString error;
    QString note;
    QVERIFY2(RunnerManager::moveFolder(from, to, QStringLiteral("bin/victory.exe"), &error, &note,
                                       [&](qint64 d, qint64 t) {
                                           last = d;
                                           total = t;
                                       },
                                       false),
             qPrintable(error));
    QVERIFY(note.isEmpty());
    QCOMPARE(total, qint64(4096 + 120 + 70000));
    QCOMPARE(last, total);
    QVERIFY(!QFileInfo::exists(from));
    QCOMPARE(QFileInfo(QDir(to).filePath(QStringLiteral("bin/victory.exe"))).size(), qint64(4096));
    QCOMPARE(QFileInfo(QDir(to).filePath(QStringLiteral("t/x86_64-pc-windows-msvc/release/victory-warm.exe"))).size(), qint64(70000));
    QVERIFY(QFileInfo(QDir(to).filePath(QStringLiteral("t/release/incremental"))).isDir());

    // a missing source fails and leaves nothing half-copied behind
    QVERIFY(!RunnerManager::moveFolder(dir.filePath(QStringLiteral("nothing")), dir.filePath(QStringLiteral("D/x")), QStringLiteral("bin/victory.exe"), &error, &note, {}, false));
    QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("D/x"))));
}

void TestRunners::rebuildThere()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    QTemporaryDir dir;
    AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
    RunnerManager m;
    m.setSettings(&settings);
    const QString id = QStringLiteral("victory-dexnom");
    ensureBuilt(m, id);
    const QString oldDir = Runners::find(id)->dataDir();
    const QString elsewhere = dir.filePath(QStringLiteral("F"));
    QSignalSpy done(&m, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(m.relocate(id, elsewhere, RunnerManager::Relocation::Rebuild, &error), qPrintable(error));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installing);
    QVERIFY(done.wait(60000));
    QVERIFY2(done.first().at(1).toBool(), qPrintable(done.first().at(2).toString()));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QCOMPARE(m.status(id).executable, QDir(elsewhere).filePath(id + QStringLiteral("/bin/runner.tar")));
    QTRY_VERIFY_WITH_TIMEOUT(!QFileInfo::exists(oldDir), 10000);
    QCOMPARE(settings.runnerLocations().value(id), QDir::cleanPath(elsewhere));
    QSignalSpy gone(&m, &RunnerManager::uninstalled);
    QVERIFY(m.uninstall(id));
    QVERIFY(gone.wait(10000));
    QVERIFY(m.relocate(id, Paths::runnersDir(), RunnerManager::Relocation::Move));
    resetLocations();
}

void TestRunners::closingDuringARebuildKeepsTheOldLocation()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    QTemporaryDir dir;
    AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
    const QString id = QStringLiteral("victory-dexnom");
    const QString elsewhere = dir.filePath(QStringLiteral("I"));
    {
        RunnerManager m;
        m.setSettings(&settings);
        ensureBuilt(m, id);
        QString error;
        QVERIFY2(m.relocate(id, elsewhere, RunnerManager::Relocation::Rebuild, &error), qPrintable(error));
        // a rebuild writes the new folder down before it builds; the launcher closes while it builds
        QCOMPARE(settings.runnerLocations().value(id), QDir::cleanPath(elsewhere));
    }
    // the build never finished, so the copy that works is the old one and the settings point there again
    QVERIFY2(settings.runnerLocations().value(id).isEmpty(), qPrintable(settings.runnerLocations().value(id)));
    RunnerManager m;
    m.setSettings(&settings);
    QCOMPARE(Runners::find(id)->dataDir(), QDir(Paths::runnersDir()).filePath(id));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QVERIFY(m.isRunnable(id));
    resetLocations();
}

/// The destructor rolls a move-and-rebuild back through the settings. `Services` owns both and today
/// declares the settings first, but nothing in either class requires that: with the settings destroyed
/// first the manager must find nothing to roll back rather than reach into a dead object.
void TestRunners::closingAfterTheSettingsAreGoneHasNothingToRollBack()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    QTemporaryDir dir;
    const QString id = QStringLiteral("victory-dexnom");
    const QString elsewhere = dir.filePath(QStringLiteral("I"));
    auto* settings = new AppSettings(dir.filePath(QStringLiteral("settings.ini")));
    auto* manager = new RunnerManager;
    manager->setSettings(settings);
    ensureBuilt(*manager, id);
    QString error;
    QVERIFY2(manager->relocate(id, elsewhere, RunnerManager::Relocation::Rebuild, &error), qPrintable(error));
    delete settings;
    delete manager;
    resetLocations();
}

void TestRunners::refusesWhileBusy()
{
    QTemporaryDir dir;
    AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
    RunnerManager m;
    m.setSettings(&settings);
    const QString id = QStringLiteral("victory-dexnom");
    const QString elsewhere = dir.filePath(QStringLiteral("G"));

    // a game or a pre-cache running with it (EmulatorController, WarmupController through Services)
    m.setInUseCheck([id](const QString& which) { return which == id ? QStringLiteral("DexNom fork is running Signal Garden; stop the game first.") : QString(); });
    QString error;
    QVERIFY(!m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error));
    QCOMPARE(error, QStringLiteral("DexNom fork is running Signal Garden; stop the game first."));
    QVERIFY(m.relocate(QStringLiteral("kelvaroq"), elsewhere, RunnerManager::Relocation::Move, &error)); // another runner is free
    QVERIFY(m.relocate(QStringLiteral("kelvaroq"), Paths::runnersDir(), RunnerManager::Relocation::Move, &error));
    m.setInUseCheck({});

    // installing or building
    if (m_haveGit) {
        QSignalSpy done(&m, &RunnerManager::installFinished);
        QVERIFY(m.install(id));
        QVERIFY(!m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error));
        QVERIFY2(error.contains(QStringLiteral("is building")), qPrintable(error));
        QVERIFY(!m.relocate(id, elsewhere, RunnerManager::Relocation::Rebuild, &error));
        const QByteArray env = qgetenv("XSEMU_RUNNERS_DIR");
        qunsetenv("XSEMU_RUNNERS_DIR");
        QVERIFY(!m.setRunnersFolder(elsewhere, &error)); // it bootstraps into the Runners folder
        qputenv("XSEMU_RUNNERS_DIR", env);
        QVERIFY2(error.contains(QStringLiteral("installing")), qPrintable(error));
        QVERIFY(done.wait(60000));
        QVERIFY(m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error));
        QVERIFY(m.busyReason(id).isEmpty() || m.status(id).state == RunnerManager::State::Moving);
        QSignalSpy moved(&m, &RunnerManager::relocated);
        if (m.status(id).state == RunnerManager::State::Moving) {
            QVERIFY(!m.install(id, &error)); // and while it moves
            QVERIFY2(error.contains(QStringLiteral("being moved")), qPrintable(error));
            QVERIFY(!m.uninstall(id, &error));
            QVERIFY(moved.wait(30000));
        }
        QVERIFY(m.relocate(id, Paths::runnersDir(), RunnerManager::Relocation::Move, &error));
        QTRY_COMPARE_WITH_TIMEOUT(m.status(id).state, RunnerManager::State::Installed, 30000);
    }

    // a folder that already has one, or its own folder
    QVERIFY(QDir().mkpath(QDir(elsewhere).filePath(id + QStringLiteral("/stuff"))));
    QVERIFY(!m.relocate(id, elsewhere, RunnerManager::Relocation::Move, &error));
    QVERIFY2(error.contains(QStringLiteral("already has")), qPrintable(error));
    QVERIFY(!m.relocate(id, Runners::find(id)->dataDir(), RunnerManager::Relocation::Move, &error));
    QVERIFY(!m.relocate(QStringLiteral("xsemu"), elsewhere, RunnerManager::Relocation::Move, &error));
    resetLocations();
}

void TestRunners::runnersFolderKeepsInstalledRunners()
{
    QTemporaryDir dir;
    const QByteArray env = qgetenv("XSEMU_RUNNERS_DIR");
    qunsetenv("XSEMU_RUNNERS_DIR");
    const QString ini = dir.filePath(QStringLiteral("settings.ini"));
    const QString a = dir.filePath(QStringLiteral("A"));
    const QString b = dir.filePath(QStringLiteral("B"));
    {
        AppSettings settings(ini);
        settings.setRunnersFolder(a);
        RunnerManager m;
        m.setSettings(&settings);
        QCOMPARE(Paths::runnersDir(), QDir::cleanPath(a));
        // one installed runner in A
        const RunnerSpec* k = Runners::find(QStringLiteral("kelvaroq"));
        QVERIFY(QDir().mkpath(QDir(k->installDir()).filePath(QStringLiteral("native"))));
        QFile exe(QDir(k->installDir()).filePath(k->executable));
        QVERIFY(exe.open(QIODevice::WriteOnly));
        exe.write("engine");
        exe.close();
        QFile rec(QDir(k->dataDir()).filePath(QStringLiteral("runner.json")));
        QVERIFY(rec.open(QIODevice::WriteOnly));
        rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), k->id}, {QStringLiteral("version"), k->pinnedVersion()}, {QStringLiteral("executable"), k->executable}}).toJson());
        rec.close();
        QCOMPARE(m.status(k->id).state, RunnerManager::State::Installed);

        QString error;
        QVERIFY2(m.setRunnersFolder(b, &error), qPrintable(error));
        QCOMPARE(Paths::runnersDir(), QDir::cleanPath(b));
        QCOMPARE(m.status(k->id).state, RunnerManager::State::Installed); // it stayed in A
        QCOMPARE(k->dataDir(), QDir(a).filePath(k->id));
        QCOMPARE(Runners::find(QStringLiteral("victory-dexnom"))->dataDir(), QDir(b).filePath(QStringLiteral("victory-dexnom")));
    }
    resetLocations();
    {
        AppSettings settings(ini);
        RunnerManager m;
        m.setSettings(&settings);
        QCOMPARE(Paths::runnersDir(), QDir::cleanPath(b));
        QCOMPARE(m.status(QStringLiteral("kelvaroq")).state, RunnerManager::State::Installed);
        QCOMPARE(Runners::find(QStringLiteral("kelvaroq"))->dataDir(), QDir(a).filePath(QStringLiteral("kelvaroq")));
        QVERIFY(m.setRunnersFolder({}));
        QCOMPARE(Paths::runnersDir(), Paths::defaultRunnersDir());
        QVERIFY(settings.runnersFolder().isEmpty());
    }
    resetLocations();
    qputenv("XSEMU_RUNNERS_DIR", env);
    {
        AppSettings settings(ini);
        RunnerManager m;
        m.setSettings(&settings);
        QString error;
        QVERIFY(!m.setRunnersFolder(b, &error)); // the environment wins
        QVERIFY(error.contains(QStringLiteral("XSEMU_RUNNERS_DIR")));
    }
    resetLocations();
}

void TestRunners::freeSpaceWarning()
{
    constexpr qint64 gb = 1024LL * 1024 * 1024;
    QString asked;
    DiskSpace::setFreeBytesFunction([&asked](const QString& path) {
        asked = path;
        return 5 * gb;
    });
    DiskSpace::Check c = DiskSpace::checkRunnerFolder(m_dir.filePath(QStringLiteral("not/made/yet")));
    QCOMPARE(asked, m_dir.filePath(QStringLiteral("not/made/yet")));
    QVERIFY(c.low);
    QCOMPARE(c.freeBytes, 5 * gb);
    QVERIFY2(c.text.startsWith(QStringLiteral("Only 5.0 GB free")) && c.text.contains(QStringLiteral("20.0 GB")), qPrintable(c.text));
    DiskSpace::setFreeBytesFunction([](const QString&) { return DiskSpace::kRunnerLowBytes; });
    c = DiskSpace::checkRunnerFolder(m_dir.path());
    QVERIFY(!c.low);
    QVERIFY2(c.text.endsWith(QStringLiteral(" free on ") + c.drive), qPrintable(c.text));
    DiskSpace::setFreeBytesFunction([](const QString&) { return DiskSpace::kRunnerLowBytes - 1; });
    QVERIFY(DiskSpace::checkRunnerFolder(m_dir.path()).low);
    DiskSpace::setFreeBytesFunction([](const QString&) { return qint64(-1); });
    c = DiskSpace::checkRunnerFolder(m_dir.path());
    QVERIFY(!c.low);
    QVERIFY(c.text.contains(QStringLiteral("unknown")));
    DiskSpace::setFreeBytesFunction(nullptr);
    QVERIFY(DiskSpace::freeBytes(m_dir.filePath(QStringLiteral("not/made/yet"))) > 0); // the real drive, from the nearest folder that exists
}

void TestRunners::uninstallDeletesOffTheUiThread()
{
    if (!m_haveGit)
        QSKIP("git is not installed");
    RunnerManager m;
    const QString id = QStringLiteral("victory-dexnom");
    ensureBuilt(m, id);
    const QString dir = Runners::find(id)->dataDir();
    QVERIFY(QFileInfo::exists(QDir(dir).filePath(QStringLiteral("t"))));
    QSignalSpy gone(&m, &RunnerManager::uninstalled);
    QString error;
    QVERIFY2(m.uninstall(id, &error), qPrintable(error));
    // the delete runs on a worker; until it lands the runner is Uninstalling and nothing else may start
    QCOMPARE(m.status(id).state, RunnerManager::State::Uninstalling);
    QVERIFY(!m.isRunnable(id));
    QVERIFY(!m.install(id, &error));
    QVERIFY2(error.contains(QStringLiteral("being uninstalled")), qPrintable(error));
    QVERIFY(!m.uninstall(id, &error));
    QVERIFY(!m.relocate(id, m_dir.filePath(QStringLiteral("H")), RunnerManager::Relocation::Move, &error));
    QVERIFY(gone.wait(10000));
    QCOMPARE(gone.first().at(0).toString(), id);
    QVERIFY2(gone.first().at(1).toBool(), qPrintable(gone.first().at(2).toString()));
    QCOMPARE(m.status(id).state, RunnerManager::State::NotInstalled);
    QVERIFY(!QFileInfo::exists(dir));
    QVERIFY(m.busyReason(id).isEmpty());
}

void TestRunners::uninstallRefusedWhileInUse()
{
    RunnerManager m;
    const QString id = QStringLiteral("kelvaroq");
    const RunnerSpec* k = Runners::find(id);
    QVERIFY(QDir().mkpath(QDir(k->installDir()).filePath(QStringLiteral("native"))));
    QFile exe(QDir(k->installDir()).filePath(k->executable));
    QVERIFY(exe.open(QIODevice::WriteOnly));
    exe.write("engine");
    exe.close();
    QFile rec(QDir(k->dataDir()).filePath(QStringLiteral("runner.json")));
    QVERIFY(rec.open(QIODevice::WriteOnly));
    rec.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), id}, {QStringLiteral("version"), k->pinnedVersion()}, {QStringLiteral("executable"), k->executable}}).toJson());
    rec.close();
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);

    m.setInUseCheck([id](const QString& which) { return which == id ? QStringLiteral("Kelvaroq is running Signal Garden; stop the game first.") : QString(); });
    QString error;
    QVERIFY(!m.uninstall(id, &error));
    QCOMPARE(error, QStringLiteral("Kelvaroq is running Signal Garden; stop the game first."));
    QCOMPARE(m.status(id).state, RunnerManager::State::Installed);
    QVERIFY(QFileInfo::exists(rec.fileName()));

    m.setInUseCheck({});
    QSignalSpy gone(&m, &RunnerManager::uninstalled);
    QVERIFY(m.uninstall(id, &error));
    QVERIFY(gone.wait(10000));
    QCOMPARE(m.status(id).state, RunnerManager::State::NotInstalled);
}

#include "tst_runners.moc"
