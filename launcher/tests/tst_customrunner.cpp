#include "app/Services.h"
#include "core/AppSettings.h"
#include "core/CustomRunner.h"
#include "core/DevFixtures.h"
#include "core/Paths.h"
#include "core/RunnerInstall.h"
#include "pages/FirstLaunchPage.h"
#include "pages/GameDetailsPage.h"
#include "pages/RunnerUi.h"
#include "pages/RunnersPage.h"
#include "pages/RunsWithPicker.h"
#include "pages/WarmupPage.h"
#include "theme/Theme.h"
#include "widgets/Badge.h"
#include "widgets/Button.h"
#include "widgets/Dialog.h"
#include "widgets/Text.h"

#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLabel>
#include <QLineEdit>
#include <QRadioButton>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QStandardPaths>
#include <QTemporaryDir>
#include <QTest>
#include <QThread>

#include <utility>
#include <vector>

namespace {

QJsonObject source()
{
    return {{QStringLiteral("commit"), QString(40, QLatin1Char('a'))},
            {QStringLiteral("tree"), QString(40, QLatin1Char('b'))}, {QStringLiteral("needsTables"), true},
            {QStringLiteral("precache"), QStringLiteral("warm")}};
}

// A source as AppSettings keeps it, with the "installed once" mark a finished build records.
QJsonObject customSource(bool installed)
{
    QJsonObject data{{QStringLiteral("commit"), QString(40, QLatin1Char('a'))},
                     {QStringLiteral("tree"), QString(40, QLatin1Char('b'))}, {QStringLiteral("needsTables"), false}};
    if (installed)
        data.insert(QStringLiteral("installed"), true);
    return data;
}

// The launcher's folders for one test, under its temporary directory; the environment is put back
// when the test ends (Services must be destroyed before this, so declare it first).
class TempLauncherEnv {
public:
    explicit TempLauncherEnv(const QTemporaryDir& dir)
    {
        QStandardPaths::setTestModeEnabled(true);
        set("XSEMU_LAUNCHER_DATA", dir.filePath(QStringLiteral("launcher")));
        set("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")));
        set("XCL_DATA_ROOT", dir.filePath(QStringLiteral("xcl")));
        set("XCL_DXIL_CACHE", dir.filePath(QStringLiteral("dxil")));
    }
    ~TempLauncherEnv()
    {
        for (const auto& saved : m_saved) {
            if (saved.second.isNull())
                qunsetenv(saved.first.constData());
            else
                qputenv(saved.first.constData(), saved.second);
        }
    }
    TempLauncherEnv(const TempLauncherEnv&) = delete;
    TempLauncherEnv& operator=(const TempLauncherEnv&) = delete;

private:
    void set(const char* name, const QString& value)
    {
        m_saved.push_back({QByteArray(name), qgetenv(name)});
        qputenv(name, value.toUtf8());
    }
    std::vector<std::pair<QByteArray, QByteArray>> m_saved;
};

// The install record, the program and one file of the user's that a finished build leaves behind.
bool writeCustomInstall(const RunnerSpec& spec, const QString& version)
{
    const QString exe = QDir(spec.installDir()).filePath(spec.executable);
    if (!QDir().mkpath(QFileInfo(exe).absolutePath()))
        return false;
    QFile program(exe);
    if (!program.open(QIODevice::WriteOnly | QIODevice::Truncate) || program.write("MZ") != 2)
        return false;
    QFile mine(QDir(spec.dataDir()).filePath(QStringLiteral("user-file.bin")));
    if (!mine.open(QIODevice::WriteOnly | QIODevice::Truncate) || mine.write("do not delete") != 13)
        return false;
    QFile record(QDir(spec.dataDir()).filePath(QStringLiteral("runner.json")));
    if (!record.open(QIODevice::WriteOnly | QIODevice::Truncate))
        return false;
    record.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec.id},
                                           {QStringLiteral("version"), version.isEmpty() ? spec.commit : version},
                                           {QStringLiteral("executable"), spec.executable},
                                           {QStringLiteral("installedAt"), QDateTime::currentDateTimeUtc().toString(Qt::ISODate)}})
                     .toJson());
    return true;
}

void seedCustomSettings(const QString& repo, const QJsonObject& data)
{
    AppSettings settings(Paths::settingsFile());
    settings.setCustomRunner(repo, data.toVariantMap());
}

// Every label and badge text a person can see under root.
QStringList visibleTexts(const QWidget* root)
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

QJsonObject entry(const QString& path, const QString& mode = QStringLiteral("100644"))
{
    return {{QStringLiteral("path"), path}, {QStringLiteral("mode"), mode}};
}

}

class TestCustomRunner : public QObject {
    Q_OBJECT

private slots:
    void onlyAcceptsGitHubRepositoryUrls();
    void detectsCompatibleLayoutAndOptionalTables();
    void readsTheForksPrecacheCommand();
    void pinSurvivesRestartWithoutChangingRecommendations();
    void launchCommandUsesSelectedConsole();
    void rejectsNonWindowsBuildOutput();
    void buildsPinnedSourceAndPublishesTheExe();
    void opensImportAndChecksInputWithoutStartingBuild();
    void addingRunnerUpdatesAllSurfacesAndSurvivesRestart();
    void removingAnInstalledCustomRunnerKeepsItsFiles();
    void notFoundCustomRunnerOffersLocate();
    void locateRefusesAnIncompleteCopy();
    void removeAsksOnlyForAnInstalledRunner();
    void removingRepairsTheDefaultAndGameChoices();
    void customRunnerCardOffersRemoveInEveryState();
};

void TestCustomRunner::onlyAcceptsGitHubRepositoryUrls()
{
    QCOMPARE(CustomRunner::githubRepo(QStringLiteral(" HTTPS://GitHub.com/DexNom/VIctory.git/ ")), QStringLiteral("DexNom/VIctory"));
    for (const QString& url : {QStringLiteral("http://github.com/o/r"), QStringLiteral("https://github.com.evil.example/o/r"),
                               QStringLiteral("https://person@github.com/o/r"), QStringLiteral("https://github.com/o/r?tag=main"),
                               QStringLiteral("https://github.com/o/r/tree/main"), QStringLiteral("https://github.com/o/../r"),
                               QStringLiteral("https://github.com/o/%72"), QStringLiteral("https://github.com/o/r#head")})
        QVERIFY(CustomRunner::githubRepo(url).isEmpty());
}

void TestCustomRunner::detectsCompatibleLayoutAndOptionalTables()
{
    QJsonArray files{entry(QStringLiteral("Cargo.toml")), entry(QStringLiteral("Cargo.lock")),
                     entry(QStringLiteral("apps/victory/Cargo.toml")), entry(QStringLiteral("apps/victory/src/main.rs")),
                     entry(QStringLiteral("crates/victory-formats/Cargo.toml"))};
    const QString tables = QStringLiteral("crates/victory-formats/src/bcpack-tables.bin");
    bool needsTables = false;
    QVERIFY(CustomRunner::matchesVictory({{QStringLiteral("tree"), files}}, &needsTables));
    QVERIFY(needsTables);
    files.append(entry(tables));
    QVERIFY(CustomRunner::matchesVictory({{QStringLiteral("tree"), files}}, &needsTables));
    QVERIFY(!needsTables);
    QVERIFY(!CustomRunner::matchesVictory({{QStringLiteral("tree"), files}, {QStringLiteral("truncated"), true}}, &needsTables));
    files.replace(5, entry(tables, QStringLiteral("120000")));
    QVERIFY(!CustomRunner::matchesVictory({{QStringLiteral("tree"), files}}, &needsTables));
    files.removeLast();
    files.removeAt(1);
    QVERIFY(!CustomRunner::matchesVictory({{QStringLiteral("tree"), files}}, &needsTables));
}

// The fork's CLI is read from its own source at the pinned commit: the two shapes the VIctory
// lineage uses to fill the shader cache, and a fork that has neither.
void TestCustomRunner::readsTheForksPrecacheCommand()
{
    const QByteArray warm = R"(
    /// Translate the shaders of a title's archives into the cache and make
    /// their compute pipelines, so that a run finds them there.
    Warm {
        #[command(flatten)]
        rays: RayOptions,
        paths: Vec<PathBuf>,
        #[arg(long)]
        jobs: Option<usize>,
        #[arg(long)]
        no_pipelines: bool,
    },
)";
    const QByteArray translate = R"(
    Translate {
        paths: Vec<PathBuf>,
        #[arg(long)]
        validate: bool,
        #[arg(long)]
        pipelines: bool,
        #[arg(long, conflicts_with_all = ["validate", "list"])]
        cache: bool,
    },
)";
    QCOMPARE(CustomRunner::precacheContract(warm), QStringLiteral("warm"));
    QCOMPARE(CustomRunner::precacheContract(translate), QStringLiteral("translate"));
    QCOMPARE(CustomRunner::precacheContract(QByteArray("fn main() { Run { } }")), QString());
    QCOMPARE(CustomRunner::precacheContract({}), QString());
}

void TestCustomRunner::pinSurvivesRestartWithoutChangingRecommendations()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const auto spec = CustomRunner::victory(QStringLiteral("dexnom/victory"), source());
    QVERIFY(spec);
    QVERIFY(spec->custom);
    QCOMPARE(spec->commit.size(), 40);
    QCOMPARE(spec->pinnedVersion(), spec->commit);
    QCOMPARE(spec->artifacts.first().second, QStringLiteral("victory.exe"));
    QCOMPARE(spec->fetches.size(), 1);
    // the tables come from the git.gtahub.st copy of upstream VIctory: GitHub's is under a DMCA block
    QVERIFY2(spec->fetches.first().url.startsWith(QLatin1String("https://git.gtahub.st/")), qPrintable(spec->fetches.first().url));
    // the fork's own CLI, read at import, decides the pre-cache command: a "warm" fork gets warm
    QVERIFY(spec->supportsPrecache());
    QCOMPARE(spec->precache.size(), 1);
    const QString gameDir = QDir::toNativeSeparators(QStringLiteral("C:/game"));
    const auto tokens = spec->tokens(QStringLiteral("C:/game"), QStringLiteral("C:/game/game.exe"), QStringLiteral("title"), QStringLiteral("anaconda"), 0);
    QCOMPARE(RunnerSpec::expand(spec->precache.first().args, tokens),
             (QStringList{QStringLiteral("warm"), QStringLiteral("--jobs"), QString::number(qMax(1, QThread::idealThreadCount())), gameDir}));
    QCOMPARE(spec->precache.first().label, QStringLiteral("Translating shaders"));
    // a "translate --cache --pipelines" fork gets that command
    QJsonObject translated = source();
    translated.insert(QStringLiteral("precache"), QStringLiteral("translate"));
    const auto translate = CustomRunner::victory(QStringLiteral("dexnom/victory"), translated);
    QVERIFY(translate && translate->supportsPrecache());
    QCOMPARE(RunnerSpec::expand(translate->precache.first().args, translate->tokens(QStringLiteral("C:/game"), QStringLiteral("C:/game/game.exe"), QStringLiteral("title"), QStringLiteral("anaconda"), 0)),
             (QStringList{QStringLiteral("translate"), QStringLiteral("--cache"), QStringLiteral("--pipelines"), QStringLiteral("--jobs"),
                          QString::number(qMax(1, QThread::idealThreadCount())), gameDir}));
    // a fork whose source defines neither is offered none, instead of a command it does not have
    QJsonObject neither = source();
    neither.remove(QStringLiteral("precache"));
    const auto plain = CustomRunner::victory(QStringLiteral("dexnom/victory"), neither);
    QVERIFY(plain && !plain->supportsPrecache());
    QVERIFY(!CustomRunner::victory(QStringLiteral("../victory"), source()));
    QVERIFY(!CustomRunner::victory(QStringLiteral("dexnom/victory"), {{QStringLiteral("commit"), QStringLiteral("main")}}));
    const QString ini = dir.filePath(QStringLiteral("settings.ini"));
    {
        AppSettings settings(ini);
        settings.setCustomRunner(spec->repo, source().toVariantMap());
        settings.setCustomRunner(QStringLiteral("invalid"), source().toVariantMap());
    }
    AppSettings restored(ini);
    RunnerManager manager;
    manager.setSettings(&restored);
    QCOMPARE(manager.specs().size(), Runners::curated().size() + 1);
    QVERIFY(manager.spec(spec->id));
    QCOMPARE(manager.spec(spec->id)->tree, spec->tree);
    QVERIFY(!Runners::find(spec->id));
    QCOMPARE(manager.spec(spec->id)->recommendFor, RunnerSpec::Vendor::Any);
}

void TestCustomRunner::launchCommandUsesSelectedConsole()
{
    const auto spec = CustomRunner::victory(QStringLiteral("fixture/victory"), source());
    QVERIFY(spec);
    for (const auto& [device, console] : {std::pair("lockhart", "series-s"), std::pair("anaconda", "series-x")}) {
        const QStringList args = RunnerSpec::expand(spec->launchArgs, spec->tokens({}, QStringLiteral("game.exe"), {}, QString::fromLatin1(device), 0));
        const qsizetype flag = args.indexOf(QStringLiteral("--console"));
        QVERIFY(flag >= 0);
        QCOMPARE(args.value(flag + 1), QString::fromLatin1(console));
    }
}

void TestCustomRunner::rejectsNonWindowsBuildOutput()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QString path = dir.filePath(QStringLiteral("victory.exe"));
    QVERIFY(!CustomRunner::isWindowsExecutable(path));
    QByteArray bytes(90, '\0');
    bytes.replace(0, 2, "MZ");
    bytes[60] = 64;
    bytes.replace(64, 6, QByteArray("PE\0\0\x64\x86", 6));
    bytes[86] = 2;
    bytes[88] = 0x0b;
    bytes[89] = 2;
    const auto write = [&path, &bytes] {
        QFile file(path);
        return file.open(QIODevice::WriteOnly | QIODevice::Truncate) && file.write(bytes) == bytes.size();
    };
    QVERIFY(write());
    QVERIFY(CustomRunner::isWindowsExecutable(path));
    bytes[87] = 0x20;
    QVERIFY(write());
    QVERIFY(!CustomRunner::isWindowsExecutable(path));
    bytes[87] = 0;
    bytes[68] = 0;
    QVERIFY(write());
    QVERIFY(!CustomRunner::isWindowsExecutable(path));
}

void TestCustomRunner::opensImportAndChecksInputWithoutStartingBuild()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QStandardPaths::setTestModeEnabled(true);
    qputenv("XSEMU_LAUNCHER_DATA", dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DATA_ROOT", dir.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XCL_DXIL_CACHE", dir.filePath(QStringLiteral("cache")).toUtf8());
    Theme::instance().install(*qApp);
    Services services;
    QSignalSpy changed(&services.runners, &RunnerManager::catalogChanged);
    RunnersPage page(services);
    page.resize(1280, 720);
    page.show();
    auto* add = page.findChild<Button*>(QStringLiteral("addCustomRunner"));
    QVERIFY(add && add->isVisible());
    add->click();
    auto* dialog = page.findChild<Dialog*>(QStringLiteral("customRunnerDialog"));
    QVERIFY(dialog && dialog->isVisible());
    auto* input = dialog->findChild<QLineEdit*>(QStringLiteral("customRunnerUrl"));
    auto* action = dialog->findChild<Button*>(QStringLiteral("customRunnerAction"));
    auto* status = dialog->findChild<Label*>(QStringLiteral("customRunnerStatus"));
    QVERIFY(input && action && status);
    QVERIFY(!action->isEnabled());
    input->setText(QStringLiteral("https://example.org/not/github"));
    action->click();
    QVERIFY(status->text().contains(QStringLiteral("Use a repository URL")));
    QVERIFY(changed.isEmpty());
    QVERIFY(services.runners.busyId().isEmpty());
}

void TestCustomRunner::buildsPinnedSourceAndPublishesTheExe()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QByteArray oldPath = qgetenv("PATH");
    const QByteArray oldRunners = qgetenv("XSEMU_RUNNERS_DIR");
    const auto restore = qScopeGuard([&] {
        qputenv("PATH", oldPath);
        if (oldRunners.isNull())
            qunsetenv("XSEMU_RUNNERS_DIR");
        else
            qputenv("XSEMU_RUNNERS_DIR", oldRunners);
    });
    qputenv("PATH", (QDir::toNativeSeparators(dir.path()) + QDir::listSeparator()).toUtf8() + oldPath);
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    const QString extension = QFileInfo(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS)).suffix();
    for (const QString& tool : {QStringLiteral("git"), QStringLiteral("cargo")}) {
        const QString path = dir.filePath(extension.isEmpty() ? tool : tool + QLatin1Char('.') + extension);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), path));
        QVERIFY(QFile::setPermissions(path, QFile::permissions(path) | QFile::ExeOwner));
    }

    QJsonObject data = source();
    data.insert(QStringLiteral("needsTables"), false);
    auto spec = CustomRunner::victory(QStringLiteral("fixture/victory"), data);
    QVERIFY(spec);
    spec->toolchains = {QStringLiteral("git")};
    RunnerInstall installer(*spec);
    QSignalSpy result(&installer, &RunnerInstall::finished);
    installer.start();
    QTRY_COMPARE_WITH_TIMEOUT(result.size(), 1, 15000);
    QVERIFY2(result.first().at(0).toBool(), qPrintable(result.first().at(1).toString()));
    QVERIFY(CustomRunner::isWindowsExecutable(QDir(spec->installDir()).filePath(QStringLiteral("victory.exe"))));
    AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
    settings.setCustomRunner(spec->repo, data.toVariantMap());
    RunnerManager manager;
    manager.setSettings(&settings);
    QVERIFY(manager.isRunnable(spec->id));
    QCOMPARE(manager.status(spec->id).installedVersion, spec->commit);
}

void TestCustomRunner::addingRunnerUpdatesAllSurfacesAndSurvivesRestart()
{
#ifndef Q_OS_WIN
    QSKIP("Adding custom runners requires Windows.");
#endif
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QByteArray oldPath = qgetenv("PATH");
    const auto restore = qScopeGuard([&] { qputenv("PATH", oldPath); });
    QStandardPaths::setTestModeEnabled(true);
    qputenv("XSEMU_LAUNCHER_DATA", dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DATA_ROOT", dir.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XCL_DXIL_CACHE", dir.filePath(QStringLiteral("cache")).toUtf8());
    qputenv("PATH", dir.path().toUtf8() + QDir::listSeparator().toLatin1() + oldPath);
    Theme::instance().install(*qApp);
    QVERIFY(DevFixtures::materialize(QStringLiteral(XSEMU_FIXTURES_DIR "/games"), dir.filePath(QStringLiteral("games"))));
    const QString extension = QFileInfo(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS)).suffix();
    for (const QString& tool : {QStringLiteral("git"), QStringLiteral("cargo")}) {
        const QString path = dir.filePath(extension.isEmpty() ? tool : tool + QLatin1Char('.') + extension);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), path));
        QVERIFY(QFile::setPermissions(path, QFile::permissions(path) | QFile::ExeOwner));
    }
    QJsonObject data = source();
    data.insert(QStringLiteral("needsTables"), false);
    const auto spec = CustomRunner::victory(QStringLiteral("fixture/victory"), data);
    QVERIFY(spec);
    const QString id = spec->id;
    const auto checkSurfaces = [&](Services& s, RunnersPage& runners, FirstLaunchPage& quickStart) {
        QVERIFY(runners.findChild<QWidget*>(QStringLiteral("runner-") + id));
        QVERIFY(!s.library.games().isEmpty());
        const Game game = s.library.games().first();
        const auto pick = [&](QWidget& page, RunsWithSelector* selector) {
            page.resize(1280, 800);
            page.show();
            QVERIFY(selector && selector->isVisible() && selector->isEnabled());
            selector->openPicker();
            auto* row = page.findChild<QWidget*>(QStringLiteral("runsWith-") + id);
            QVERIFY(row && row->isVisible());
            QTest::mouseClick(row, Qt::LeftButton);
            QCOMPARE(s.settings.runnerFor(game.titleId()), id);
            s.settings.clearGameOverride(game.titleId(), QStringLiteral("runner"));
        };
        GameDetailsPage details(s);
        details.setGame(game);
        pick(details, details.runsWith());
        WarmupPage warmup(s);
        pick(warmup, warmup.findChild<RunsWithSelector*>(QStringLiteral("warmupRunner")));
        quickStart.setStep(FirstLaunchPage::RunnerStep);
        quickStart.show();
        auto* radio = quickStart.findChild<QRadioButton*>(QStringLiteral("quickStartRunner-") + id);
        QVERIFY(radio && radio->isVisible() && radio->isEnabled());
        radio->click();
        QVERIFY(radio->isChecked());
    };
    {
        Services s;
        s.settings.setArtLookups(false);
        s.settings.setGameFolders({dir.filePath(QStringLiteral("games"))});
        s.library.rescanNow();
        RunnersPage runners(s);
        FirstLaunchPage quickStart(s);
        quickStart.setStep(FirstLaunchPage::RunnerStep);
        runners.resize(1280, 800);
        runners.show();
        auto* add = runners.findChild<Button*>(QStringLiteral("addCustomRunner"));
        QVERIFY(add && add->isVisible());
        add->click();
        auto* dialog = runners.findChild<Dialog*>(QStringLiteral("customRunnerDialog"));
        QVERIFY(dialog && dialog->isVisible());
        QSignalSpy finished(&s.runners, &RunnerManager::installFinished);
        QString error;
        QVERIFY2(s.runners.buildCustom(spec->repo, data, &error), qPrintable(error));
        QTRY_COMPARE_WITH_TIMEOUT(finished.count(), 1, 20000);
        QVERIFY2(finished.first().at(1).toBool(), qPrintable(finished.first().at(2).toString()));
        QVERIFY(s.runners.isRunnable(id));
        QFile saved(s.settings.fileName());
        QVERIFY(saved.open(QIODevice::ReadOnly));
        QVERIFY(saved.readAll().contains(spec->commit.toUtf8()));
        dialog->dismiss();
        checkSurfaces(s, runners, quickStart);
    }
    Services s;
    s.library.rescanNow();
    QVERIFY(s.runners.isRunnable(id));
    RunnersPage runners(s);
    FirstLaunchPage quickStart(s);
    checkSurfaces(s, runners, quickStart);
}

void TestCustomRunner::removingAnInstalledCustomRunnerKeepsItsFiles()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    QVERIFY(writeCustomInstall(*spec, {}));
    seedCustomSettings(repo, customSource(true));
    QString error;
    {
        Services s;
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Installed);
        QVERIFY(s.runners.isRunnable(spec->id));
        QVERIFY2(!s.runners.removeCustomRunner(QStringLiteral("victory-dexnom"), QStringLiteral("xsemu"), &error),
                 "a curated runner must never be removable");
        QVERIFY2(error.contains(QStringLiteral("comes with")), qPrintable(error));
        s.runners.setInUseCheck([](const QString&) { return QStringLiteral("It is running a game; stop it first."); });
        QVERIFY(!s.runners.removeCustomRunner(spec->id, QStringLiteral("xsemu"), &error));
        QVERIFY2(error.contains(QStringLiteral("running")), qPrintable(error));
        s.runners.setInUseCheck({});
        QSignalSpy catalog(&s.runners, &RunnerManager::catalogChanged);
        QSignalSpy removed(&s.runners, &RunnerManager::customRunnerRemoved);
        QVERIFY2(s.runners.removeCustomRunner(spec->id, QStringLiteral("xsemu"), &error), qPrintable(error));
        QCOMPARE(catalog.count(), 1);
        QCOMPARE(removed.count(), 1);
        QVERIFY(removed.first().at(1).toBool());
        QVERIFY(!s.runners.spec(spec->id));
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Unavailable);
        QVERIFY(s.settings.customRunners().isEmpty());
        // Remove changes the launcher's configuration only: the program, the install record and the
        // user's own file in the folder are all still there
        QVERIFY(QFileInfo::exists(QDir(spec->installDir()).filePath(spec->executable)));
        QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json"))));
        QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("user-file.bin"))));
    }
    Services restarted;
    QVERIFY(!restarted.runners.spec(spec->id));
    QVERIFY(restarted.settings.customRunners().isEmpty());
}

void TestCustomRunner::notFoundCustomRunnerOffersLocate()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    // it was installed here once; the folder was deleted or moved away, so only the entry is left
    seedCustomSettings(repo, customSource(true));
    QVERIFY(!QFileInfo::exists(spec->dataDir()));
    QString error;
    QString moved;
    {
        Services s;
        const RunnerManager::Status st = s.runners.status(spec->id);
        QCOMPARE(st.state, RunnerManager::State::Missing);
        QVERIFY(st.error.isEmpty());
        QVERIFY(!s.runners.isRunnable(spec->id));
        QVERIFY(RunnerUi::statusDetail(s, *spec, st).contains(QStringLiteral("gone")));

        RunnersPage page(s);
        page.resize(1280, 800);
        page.show();
        QWidget* card = page.findChild<QWidget*>(QStringLiteral("runner-") + spec->id);
        QVERIFY(card);
        QVERIFY(visibleTexts(card).contains(QStringLiteral("Not found")));
        auto* locate = card->findChild<Button*>(QStringLiteral("locate-") + spec->id);
        auto* remove = card->findChild<Button*>(QStringLiteral("remove-") + spec->id);
        QVERIFY(locate && locate->isVisibleTo(card) && locate->isEnabled());
        QVERIFY(remove && remove->isVisibleTo(card) && remove->isEnabled());
        auto* install = card->findChild<Button*>(QStringLiteral("install-") + spec->id);
        QVERIFY(install && !install->isVisibleTo(card));
        auto* uninstall = card->findChild<Button*>(QStringLiteral("uninstall-") + spec->id);
        QVERIFY(uninstall && !uninstall->isVisibleTo(card));

        // a folder with no install in it is refused, and the entry stays as it was
        QVERIFY(!s.runners.locate(spec->id, dir.path(), &error));
        QVERIFY2(error.contains(QStringLiteral("does not hold")), qPrintable(error));
        QVERIFY(s.runners.spec(spec->id));
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Missing);

        // the user moved its folder: picking the folder that now holds it points the entry there
        const QString holder = dir.filePath(QStringLiteral("moved"));
        moved = QDir(holder).filePath(spec->id);
        {
            QVERIFY(QDir().mkpath(QDir(moved).filePath(QStringLiteral("bin"))));
            QFile program(QDir(moved).filePath(QStringLiteral("bin/victory.exe")));
            QVERIFY(program.open(QIODevice::WriteOnly | QIODevice::Truncate));
            QVERIFY(program.write("MZ") == 2);
            QFile record(QDir(moved).filePath(QStringLiteral("runner.json")));
            QVERIFY(record.open(QIODevice::WriteOnly | QIODevice::Truncate));
            record.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id},
                                                  {QStringLiteral("version"), spec->commit},
                                                  {QStringLiteral("executable"), spec->executable}})
                             .toJson());
        }
        QVERIFY2(s.runners.locate(spec->id, holder, &error), qPrintable(error));
        QCOMPARE(QDir::cleanPath(s.runners.location(spec->id)), QDir::cleanPath(holder));
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Installed);
        QVERIFY(s.runners.spec(spec->id));
    }
    Services restarted;
    QVERIFY(restarted.runners.spec(spec->id));
    QCOMPARE(restarted.runners.status(spec->id).state, RunnerManager::State::Installed);
    QCOMPARE(QDir::cleanPath(restarted.runners.location(spec->id)), QDir::cleanPath(QFileInfo(moved).absolutePath()));
}

void TestCustomRunner::locateRefusesAnIncompleteCopy()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    seedCustomSettings(repo, customSource(true));
    Services s;
    QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Missing);
    QString error;
    // a half-copied folder: the record is there, the program is not. Pointing the entry at it would
    // show a broken install and take Locate away, so it is refused and the entry stays missing
    const QString holder = dir.filePath(QStringLiteral("half"));
    const QString moved = QDir(holder).filePath(spec->id);
    QVERIFY(QDir().mkpath(QDir(moved).filePath(QStringLiteral("bin"))));
    {
        QFile record(QDir(moved).filePath(QStringLiteral("runner.json")));
        QVERIFY(record.open(QIODevice::WriteOnly | QIODevice::Truncate));
        record.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id},
                                              {QStringLiteral("version"), spec->commit},
                                              {QStringLiteral("executable"), spec->executable}})
                         .toJson());
    }
    QVERIFY(!s.runners.locate(spec->id, holder, &error));
    QVERIFY2(error.contains(QStringLiteral("incomplete")), qPrintable(error));
    QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Missing);
    QVERIFY(s.settings.runnerLocations().value(spec->id).isEmpty());
    // a record that does not name a program is no install either
    {
        QFile record(QDir(moved).filePath(QStringLiteral("runner.json")));
        QVERIFY(record.open(QIODevice::WriteOnly | QIODevice::Truncate));
        record.write("{}");
    }
    QVERIFY(!s.runners.locate(spec->id, holder, &error));
    QVERIFY2(error.contains(QStringLiteral("does not name its program")), qPrintable(error));
    // the whole copy is accepted, and the runner is installed there
    {
        QFile program(QDir(moved).filePath(QStringLiteral("bin/victory.exe")));
        QVERIFY(program.open(QIODevice::WriteOnly | QIODevice::Truncate));
        QVERIFY(program.write("MZ") == 2);
        QFile record(QDir(moved).filePath(QStringLiteral("runner.json")));
        QVERIFY(record.open(QIODevice::WriteOnly | QIODevice::Truncate));
        record.write(QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id},
                                              {QStringLiteral("version"), spec->commit},
                                              {QStringLiteral("executable"), spec->executable}})
                         .toJson());
    }
    QVERIFY2(s.runners.locate(spec->id, holder, &error), qPrintable(error));
    QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Installed);
    QCOMPARE(QDir::cleanPath(s.runners.location(spec->id)), QDir::cleanPath(holder));
}

void TestCustomRunner::removeAsksOnlyForAnInstalledRunner()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    seedCustomSettings(repo, customSource(true));
    {
        // already missing: nothing can be lost, so one click removes it and no question is asked
        Services s;
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Missing);
        RunnersPage page(s);
        page.resize(1280, 800);
        page.show();
        QWidget* card = page.findChild<QWidget*>(QStringLiteral("runner-") + spec->id);
        QVERIFY(card);
        auto* remove = card->findChild<Button*>(QStringLiteral("remove-") + spec->id);
        QVERIFY(remove && remove->isVisibleTo(card));
        remove->click();
        QVERIFY(!page.findChild<Dialog*>(QStringLiteral("removeCustomRunner")));
        QVERIFY(!s.runners.spec(spec->id));
        QVERIFY(s.settings.customRunners().isEmpty());
    }
    QVERIFY(writeCustomInstall(*spec, {}));
    seedCustomSettings(repo, customSource(true));
    {
        // still installed: the question comes first, and nothing changes until it is answered
        Services s;
        QCOMPARE(s.runners.status(spec->id).state, RunnerManager::State::Installed);
        RunnersPage page(s);
        page.resize(1280, 800);
        page.show();
        QWidget* card = page.findChild<QWidget*>(QStringLiteral("runner-") + spec->id);
        QVERIFY(card);
        auto* remove = card->findChild<Button*>(QStringLiteral("remove-") + spec->id);
        QVERIFY(remove && remove->isVisibleTo(card));
        remove->click();
        auto* dialog = page.findChild<Dialog*>(QStringLiteral("removeCustomRunner"));
        QVERIFY(dialog && dialog->isVisible());
        QVERIFY(s.runners.spec(spec->id));
        QVERIFY(!s.settings.customRunners().isEmpty());
        auto* confirm = dialog->findChild<Button*>(QStringLiteral("confirmRemoveCustomRunner"));
        QVERIFY(confirm);
        confirm->click();
        QVERIFY(!s.runners.spec(spec->id));
        QVERIFY(s.settings.customRunners().isEmpty());
        QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("runner.json"))));
        QVERIFY(QFileInfo::exists(QDir(spec->dataDir()).filePath(QStringLiteral("user-file.bin"))));
    }
}

void TestCustomRunner::removingRepairsTheDefaultAndGameChoices()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QByteArray oldGpu = qgetenv("XSEMU_GPU");
    qputenv("XSEMU_GPU", "10de:NVIDIA GPU (sample)");
    const auto restoreGpu = qScopeGuard([oldGpu] {
        if (oldGpu.isNull())
            qunsetenv("XSEMU_GPU");
        else
            qputenv("XSEMU_GPU", oldGpu);
    });
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    QVERIFY(writeCustomInstall(*spec, {}));
    seedCustomSettings(repo, customSource(true));
    QString recommended;
    {
        Services s;
        QTRY_VERIFY_WITH_TIMEOUT(s.hardware.ready(), 10000);
        recommended = RunnerUi::recommendation(s).runnerId;
        QVERIFY(recommended != spec->id);
#ifdef Q_OS_WIN
        // a custom runner is Windows-only, so on this PC the recommendation is a curated one; on Linux
        // every curated third-party runner is unpinned, and XSEmu Core is the recommendation
        QVERIFY2(recommended != QLatin1String("xsemu"), "the fixture PC is NVIDIA, so a curated runner is recommended");
#endif
        s.settings.setDefaultRunner(spec->id);
        s.settings.setGameOverride(QStringLiteral("title-a"), QStringLiteral("runner"), spec->id);
        s.settings.setGameOverride(QStringLiteral("title-b"), QStringLiteral("runner"), QStringLiteral("xsemu"));
        QCOMPARE(s.settings.runnerFor(QStringLiteral("title-a")), spec->id);
        QString error;
        QVERIFY2(RunnerUi::removeCustomRunner(s, spec->id, &error), qPrintable(error));
        QCOMPARE(s.settings.defaultRunner(), recommended);
        QVERIFY(!s.settings.gameOverrides(QStringLiteral("title-a")).contains(QStringLiteral("runner")));
        QCOMPARE(s.settings.runnerFor(QStringLiteral("title-a")), recommended);
        // a game that chose another runner keeps its choice
        QCOMPARE(s.settings.gameOverrides(QStringLiteral("title-b")).value(QStringLiteral("runner")).toString(), QStringLiteral("xsemu"));
    }
    Services restarted;
    QVERIFY(!restarted.runners.spec(spec->id));
    QCOMPARE(restarted.settings.defaultRunner(), recommended);
    QVERIFY(!restarted.settings.gameOverrides(QStringLiteral("title-a")).contains(QStringLiteral("runner")));
    QCOMPARE(restarted.settings.runnerFor(QStringLiteral("title-a")), recommended);
}

void TestCustomRunner::customRunnerCardOffersRemoveInEveryState()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    TempLauncherEnv env(dir);
    Theme::instance().install(*qApp);
    const QString repo = QStringLiteral("fixture/victory");
    const auto spec = CustomRunner::victory(repo, customSource(true));
    QVERIFY(spec);
    struct StateCase {
        RunnerManager::State state;
        QString version; // empty: the pinned commit
        bool program;
        bool folder;
        bool installedBefore;
    };
    const StateCase cases[] = {
        {RunnerManager::State::Installed, {}, true, true, true},
#ifdef Q_OS_WIN
        // an installed version that is not the pinned commit; a custom runner is Windows-only, so a
        // Linux build never sees this state
        {RunnerManager::State::UpdateAvailable, QStringLiteral("0ld0c0mm"), true, true, true},
#endif
        {RunnerManager::State::Failed, {}, false, true, true},
#ifdef Q_OS_WIN
        // a custom runner is Windows-only: elsewhere it is "Not available on this PC", not "Not installed"
        {RunnerManager::State::NotInstalled, {}, false, false, false},
#endif
        {RunnerManager::State::Missing, {}, false, false, true},
    };
    for (const StateCase& c : cases) {
        QDir(spec->dataDir()).removeRecursively();
        if (c.folder) {
            QVERIFY(writeCustomInstall(*spec, c.version));
            if (!c.program)
                QVERIFY(QFile::remove(QDir(spec->installDir()).filePath(spec->executable)));
        }
        seedCustomSettings(repo, customSource(c.installedBefore));
        Services s;
        const RunnerManager::Status st = s.runners.status(spec->id);
        QVERIFY2(st.state == c.state, qPrintable(QStringLiteral("state %1, wanted %2").arg(int(st.state)).arg(int(c.state))));
        RunnersPage page(s);
        page.resize(1280, 800);
        page.show();
        QWidget* card = page.findChild<QWidget*>(QStringLiteral("runner-") + spec->id);
        QVERIFY(card);
        auto* remove = card->findChild<Button*>(QStringLiteral("remove-") + spec->id);
        auto* locate = card->findChild<Button*>(QStringLiteral("locate-") + spec->id);
        auto* uninstall = card->findChild<Button*>(QStringLiteral("uninstall-") + spec->id);
        QVERIFY(remove && locate && uninstall);
        QVERIFY2(remove->isVisibleTo(card), qPrintable(QStringLiteral("no Remove in state %1").arg(int(c.state))));
        QVERIFY(remove->isEnabled());
        QCOMPARE(locate->isVisibleTo(card), c.state == RunnerManager::State::Missing);
        QVERIFY(!uninstall->isVisibleTo(card));
    }
}

QTEST_MAIN(TestCustomRunner)
#include "tst_customrunner.moc"
