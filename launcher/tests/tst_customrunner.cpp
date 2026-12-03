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

#include <QCryptographicHash>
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
#include <QUrl>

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

// A valid local Victory checkout for build tests: the layout check passes, its CLI declares
// Play/warm, and its tables file is present so importing and building it needs no network.
bool writeVictoryFolder(const QString& folder)
{
    if (!QDir().mkpath(folder + QStringLiteral("/.git")))
        return false;
    {
        QFile config(folder + QStringLiteral("/.git/config"));
        if (!config.open(QIODevice::WriteOnly | QIODevice::Text)
            || config.write("[remote \"origin\"]\n\turl = https://github.com/SavageCore/VIctory-NVIDIA.git\n") <= 0)
            return false;
    }
    if (!QDir().mkpath(folder + QStringLiteral("/apps/victory/src")))
        return false;
    if (!QDir().mkpath(folder + QStringLiteral("/crates/victory-formats/src")))
        return false;
    const auto writeFile = [&](const QString& rel, const QByteArray& text) {
        QFile f(folder + QLatin1Char('/') + rel);
        return f.open(QIODevice::WriteOnly | QIODevice::Truncate) && f.write(text) == text.size();
    };
    return writeFile(QStringLiteral("Cargo.toml"), "[workspace]\n")
        && writeFile(QStringLiteral("Cargo.lock"), "# lock\n")
        && writeFile(QStringLiteral("apps/victory/Cargo.toml"), "[package]\nname = \"victory\"\n")
        && writeFile(QStringLiteral("apps/victory/src/main.rs"),
                     "fn main() {\n    enum Cli {\n        Play { game: String },\n        Warm { paths: Vec<String> },\n        GetD3d12,\n    }\n}\n")
        && writeFile(QStringLiteral("crates/victory-formats/Cargo.toml"), "[package]\nname = \"victory-formats\"\n")
        && writeFile(QStringLiteral("crates/victory-formats/src/bcpack-tables.bin"), QByteArray());
}

}

class TestCustomRunner : public QObject {
    Q_OBJECT

private slots:
    void onlyAcceptsGitHubRepositoryUrls();
    void detectsCompatibleLayoutAndOptionalTables();
    void readsTheForksPrecacheCommand();
    void localRunnerUsesTheBinaryItsCargoDeclares();
    void localRunnerBuildsThePackageItsCargoDeclares();
    void pinSurvivesRestartWithoutChangingRecommendations();
    void remoteRunnerRecoversContractFromPinnedCheckout();
    void launchCommandUsesSelectedConsole();
    void rejectsNonWindowsBuildOutput();
    void buildsPinnedSourceAndPublishesTheExe();
    void fetchPublishesItsDataAndKeepsAFileAlreadyThere();
    void opensImportAndChecksInputWithoutStartingBuild();
    void addingRunnerUpdatesAllSurfacesAndSurvivesRestart();
    void removingAnInstalledCustomRunnerKeepsItsFiles();
    void notFoundCustomRunnerOffersLocate();
    void locateRefusesAnIncompleteCopy();
    void removeAsksOnlyForAnInstalledRunner();
    void removingRepairsTheDefaultAndGameChoices();
    void customRunnerCardOffersRemoveInEveryState();
    void localRunnerNamingAndDescription();
    void localRunnerDescriptionIsEditableAndSurvivesRestart();
    void rebuildInstalledCustomRunnerInPlace();
    void rebuildWarmStepUsesFullArguments();
    void rebuildPrecacheRunsEveryStep();
    void releaseRunnerFetchesD3d12Runtime();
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

void TestCustomRunner::localRunnerUsesTheBinaryItsCargoDeclares()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QVERIFY(writeVictoryFolder(dir.path()));
    QFile manifest(QDir(dir.path()).filePath(QStringLiteral("apps/victory/Cargo.toml")));
    QVERIFY(manifest.open(QIODevice::WriteOnly | QIODevice::Truncate));
    const QByteArray toml = "[package]\nname = \"victory\"\n\n[[bin]]\nname = \"whiplash-nvidia\"\npath = \"src/main.rs\"\n";
    QCOMPARE(manifest.write(toml), toml.size());
    manifest.close();
    QFile mainRs(QDir(dir.path()).filePath(QStringLiteral("apps/victory/src/main.rs")));
    QVERIFY(mainRs.open(QIODevice::WriteOnly | QIODevice::Truncate));
    const QByteArray cli = "enum Cli { Play { game: String }, Warm { paths: Vec<String> } }\n";
    QCOMPARE(mainRs.write(cli), cli.size());
    mainRs.close();
    QJsonObject data{{QStringLiteral("needsTables"), false}, {QStringLiteral("precache"), QStringLiteral("warm")}, {QStringLiteral("play"), true}};
    const auto spec = CustomRunner::victoryLocal(QStringLiteral("Whiplash (NVIDIA)"), dir.path(), data);
    QVERIFY(spec);
    QCOMPARE(spec->executable, QStringLiteral("whiplash-nvidia.exe"));
    QCOMPARE(spec->artifacts, (QList<QPair<QString, QString>>{{QStringLiteral("x86_64-pc-windows-msvc/release/whiplash-nvidia.exe"),
                                                               QStringLiteral("whiplash-nvidia.exe")}}));
    const QStringList& step = spec->buildSteps.first();
    QCOMPARE(step.value(step.indexOf(QStringLiteral("-p")) + 1), QStringLiteral("victory"));
    QCOMPARE(step.value(step.indexOf(QStringLiteral("--bin")) + 1), QStringLiteral("whiplash-nvidia"));
    QVERIFY(spec->launchArgs.contains(QStringLiteral("{seriesS}")));
    const auto seriesSArgs = RunnerSpec::expand(spec->launchArgs, spec->tokens(QString(), QString(), QString(), QStringLiteral("lockhart"), 0));
    QVERIFY(seriesSArgs.contains(QStringLiteral("--series-s")));
    const auto seriesXArgs = RunnerSpec::expand(spec->launchArgs, spec->tokens(QString(), QString(), QString(), QStringLiteral("anaconda"), 0));
    QVERIFY(!seriesXArgs.contains(QStringLiteral("--series-s")));
    QVERIFY(spec->runtimeFetchArgs.isEmpty()); // Whiplash has no getter
    QVERIFY(spec->runtimeFetchFromNuget);
    const QByteArray withGetter = "[package]\nname = \"victory\"\n\n[[bin]]\nname = \"whiplash-nvidia\"\n"
                                  "path = \"src/main.rs\"\n\nGetD3d12,\n";
    QVERIFY(manifest.open(QIODevice::WriteOnly | QIODevice::Truncate));
    QCOMPARE(manifest.write(withGetter), withGetter.size());
    manifest.close();
    QVERIFY(mainRs.open(QIODevice::WriteOnly | QIODevice::Truncate));
    const QByteArray cliWithGetter = "enum Cli { Play { game: String }, Warm { paths: Vec<String> }, GetD3d12 }\n";
    QCOMPARE(mainRs.write(cliWithGetter), cliWithGetter.size());
    mainRs.close();
    const auto getter = CustomRunner::victoryLocal(QStringLiteral("Whiplash (NVIDIA)"), dir.path(), data);
    QVERIFY(getter);
    QVERIFY(getter->runtimeFetchArgs.contains(QStringLiteral("get-d3d12")));
    QVERIFY(!getter->runtimeFetchFromNuget);
}

void TestCustomRunner::localRunnerBuildsThePackageItsCargoDeclares()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    QVERIFY(writeVictoryFolder(dir.path()));
    const QJsonObject data{{QStringLiteral("needsTables"), false}, {QStringLiteral("precache"), QStringLiteral("warm")}, {QStringLiteral("play"), true}};
    const auto buildWith = [&](const QByteArray& toml) -> std::optional<QStringList> {
        QFile manifest(QDir(dir.path()).filePath(QStringLiteral("apps/victory/Cargo.toml")));
        if (!manifest.open(QIODevice::WriteOnly | QIODevice::Truncate) || manifest.write(toml) != toml.size())
            return std::nullopt;
        manifest.close();
        const auto spec = CustomRunner::victoryLocal(QStringLiteral("Fork"), dir.path(), data);
        if (!spec)
            return std::nullopt;
        const QStringList& step = spec->buildSteps.first();
        return QStringList{step.value(step.indexOf(QStringLiteral("-p")) + 1), step.value(step.indexOf(QStringLiteral("--bin")) + 1), spec->executable};
    };
    // a renamed package with a binary of its own builds both under their declared names
    QCOMPARE(buildWith("[package]\nname = \"fork-app\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"fork\"\npath = \"src/main.rs\"\n"),
             (QStringList{QStringLiteral("fork-app"), QStringLiteral("fork"), QStringLiteral("fork.exe")}));
    // with no [[bin]], Cargo names the binary after the package; other name keys are not the package's
    QCOMPARE(buildWith("[package]\nname = \"fork-app\"\n\n[lib]\nname = \"fork_lib\"\n"),
             (QStringList{QStringLiteral("fork-app"), QStringLiteral("fork-app"), QStringLiteral("fork-app.exe")}));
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
    // the tables come from the community mirror's copy of upstream VIctory: GitHub's is under a DMCA block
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

void TestCustomRunner::remoteRunnerRecoversContractFromPinnedCheckout()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QByteArray oldRunners = qgetenv("XSEMU_RUNNERS_DIR");
    const auto restore = qScopeGuard([&] {
        if (oldRunners.isEmpty())
            qunsetenv("XSEMU_RUNNERS_DIR");
        else
            qputenv("XSEMU_RUNNERS_DIR", oldRunners);
    });
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    const auto spec = CustomRunner::victory(QStringLiteral("kayu-fg/victory-nvidia-kayu"), source());
    QVERIFY(spec);
    QVERIFY(!spec->launchArgs.first().startsWith(QStringLiteral("play")));
    // A legacy remote install has no contract in runner.json, but its pinned checkout does.
    QVERIFY(writeVictoryFolder(spec->checkoutDir()));
    AppSettings settings(dir.filePath(QStringLiteral("settings.ini")));
    settings.setCustomRunner(spec->repo, source().toVariantMap());
    RunnerManager manager;
    manager.setSettings(&settings);
    const RunnerSpec* recovered = manager.spec(spec->id);
    QVERIFY(recovered);
    QCOMPARE(recovered->launchArgs.first(), QStringLiteral("play"));
    QCOMPARE(recovered->precache.size(), 2);
    QCOMPARE(recovered->precache.at(1).args.first(), QStringLiteral("warm"));
    QVERIFY(recovered->precache.at(1).args.contains(QStringLiteral("--used")));
    QVERIFY(!recovered->precache.at(1).args.contains(QStringLiteral("{gameDir}")));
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

void TestCustomRunner::fetchPublishesItsDataAndKeepsAFileAlreadyThere()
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
    const QByteArray tables("downloaded tables");
    const QString served = dir.filePath(QStringLiteral("bcpack-tables.bin"));
    {
        QFile f(served);
        QVERIFY(f.open(QIODevice::WriteOnly) && f.write(tables) == tables.size());
    }
    QJsonObject data = source();
    data.insert(QStringLiteral("needsTables"), false);
    auto spec = CustomRunner::victory(QStringLiteral("fixture/victory"), data);
    QVERIFY(spec);
    spec->toolchains = {QStringLiteral("git")};
    const QString to = QStringLiteral("crates/victory-formats/src/bcpack-tables.bin");
    spec->fetches = {{QUrl::fromLocalFile(served).toString(), QString::fromLatin1(QCryptographicHash::hash(tables, QCryptographicHash::Sha256).toHex()), to}};
    const QString placed = QDir(spec->checkoutDir()).filePath(to);
    const auto install = [&] {
        RunnerInstall installer(*spec);
        QSignalSpy result(&installer, &RunnerInstall::finished);
        installer.start();
        return result.wait(15000) && result.first().at(0).toBool();
    };
    const auto contents = [&] {
        QFile f(placed);
        return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray();
    };

    // nothing there: the download itself is published, not a link to a part file that is then deleted
    QVERIFY(install());
    QVERIFY(!QFileInfo(placed).isSymLink());
    QCOMPARE(contents(), tables);
    QVERIFY(!QFileInfo::exists(placed + QStringLiteral(".part")));

    // a file already in place when the download finishes is kept, and the download is dropped
    const QByteArray mine("the user's own tables");
    {
        QFile f(placed);
        QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate) && f.write(mine) == mine.size());
    }
    QVERIFY(install());
    QCOMPARE(contents(), mine);
    QVERIFY(!QFileInfo::exists(placed + QStringLiteral(".part")));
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

void TestCustomRunner::localRunnerNamingAndDescription()
{
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QString folder = dir.filePath(QStringLiteral("VIctory-NVIDIA"));
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/.git")));
    const auto writeConfig = [&](const QByteArray& text) {
        QFile config(folder + QStringLiteral("/.git/config"));
        QVERIFY(config.open(QIODevice::WriteOnly | QIODevice::Truncate | QIODevice::Text));
        QVERIFY(config.write(text) == text.size());
    };
    writeConfig("[remote \"origin\"]\n\turl = git@github.com:SavageCore/VIctory-NVIDIA.git\n"
                "[remote \"upstream\"]\n\turl = https://github.com/trustno1-coder/VIctory-NVIDIA.git\n");
    // origin names the runner when both remotes exist
    QCOMPARE(CustomRunner::gitHubRepo(folder), QStringLiteral("SavageCore/VIctory-NVIDIA"));
    writeConfig("[remote \"upstream\"]\n\turl = https://github.com/trustno1-coder/VIctory-NVIDIA/\n");
    QCOMPARE(CustomRunner::gitHubRepo(folder), QStringLiteral("trustno1-coder/VIctory-NVIDIA"));
    writeConfig("[core]\n\trepositoryformatversion = 0\n");
    QVERIFY(CustomRunner::gitHubRepo(folder).isEmpty());
    QVERIFY(CustomRunner::gitHubRepo(dir.filePath(QStringLiteral("missing"))).isEmpty());

    QJsonObject data{{QStringLiteral("needsTables"), false},
                     {QStringLiteral("precache"), QStringLiteral("warm")},
                     {QStringLiteral("play"), true},
                     {QStringLiteral("summary"), QStringLiteral("  My water build  ")}};
    const auto spec = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, data);
    QVERIFY(spec);
    QCOMPARE(spec->summary, QStringLiteral("My water build"));
    QCOMPARE(spec->settingsKey(), QStringLiteral("local:") + folder.toLower());
    QCOMPARE(spec->launchArgs.first(), QStringLiteral("play"));
    // an empty description falls back to the stock line, within the length cap
    QJsonObject blank{{QStringLiteral("needsTables"), false}};
    const auto stock = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, blank);
    QVERIFY(stock);
    QCOMPARE(stock->summary, CustomRunner::defaultLocalSummary());
    QJsonObject overlong{{QStringLiteral("needsTables"), false},
                         {QStringLiteral("summary"), QString(400, QLatin1Char('x'))}};
    QCOMPARE(CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, overlong)->summary.size(),
             CustomRunner::kLocalSummaryMaxLength);
}

void TestCustomRunner::localRunnerDescriptionIsEditableAndSurvivesRestart()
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
    const QString extension = QFileInfo(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS)).suffix();
    for (const QString& tool : {QStringLiteral("git"), QStringLiteral("cargo")}) {
        const QString path = dir.filePath(extension.isEmpty() ? tool : tool + QLatin1Char('.') + extension);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), path));
        QVERIFY(QFile::setPermissions(path, QFile::permissions(path) | QFile::ExeOwner));
    }
    const QString folder = dir.filePath(QStringLiteral("VIctory-NVIDIA"));
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/.git")));
    QFile config(folder + QStringLiteral("/.git/config"));
    QVERIFY(config.open(QIODevice::WriteOnly | QIODevice::Text));
    QVERIFY(config.write("[remote \"origin\"]\n\turl = https://github.com/SavageCore/VIctory-NVIDIA.git\n") > 0);
    config.close();
    // A realistic Victory checkout: the layout check passes, the CLI declares the same
    // Play/warm contract the test data records, and the tables are already present so no
    // fetch runs.
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/apps/victory/src")));
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/crates/victory-formats/src")));
    const auto writeFile = [&](const QString& rel, const QByteArray& text) {
        QFile f(folder + QLatin1Char('/') + rel);
        return f.open(QIODevice::WriteOnly | QIODevice::Truncate) && f.write(text) == text.size();
    };
    QVERIFY(writeFile(QStringLiteral("Cargo.toml"), "[workspace]\n"));
    QVERIFY(writeFile(QStringLiteral("Cargo.lock"), "# lock\n"));
    QVERIFY(writeFile(QStringLiteral("apps/victory/Cargo.toml"), "[package]\nname = \"victory\"\n"));
    QVERIFY(writeFile(QStringLiteral("apps/victory/src/main.rs"),
                       "fn main() {\n    enum Cli {\n        Play { game: String },\n        Warm { paths: Vec<String> },\n        GetD3d12,\n    }\n}\n"));
    QVERIFY(writeFile(QStringLiteral("crates/victory-formats/Cargo.toml"), "[package]\nname = \"victory-formats\"\n"));
    QVERIFY(writeFile(QStringLiteral("crates/victory-formats/src/bcpack-tables.bin"), QByteArray()));
    QJsonObject data{{QStringLiteral("needsTables"), false},
                     {QStringLiteral("precache"), QStringLiteral("warm")},
                     {QStringLiteral("play"), true},
                     {QStringLiteral("summary"), QStringLiteral("My port branch")}};
    const auto made = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, data);
    QVERIFY(made);
    const QString id = made->id;
    Services s;
    QSignalSpy finished(&s.runners, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(s.runners.buildCustomLocal(QStringLiteral("VIctory-NVIDIA"), folder, data, &error), qPrintable(error));
    QTRY_COMPARE_WITH_TIMEOUT(finished.count(), 1, 20000);
    QVERIFY2(finished.first().at(1).toBool(), qPrintable(finished.first().at(2).toString()));
    QVERIFY(s.runners.isRunnable(id));
    QCOMPARE(s.runners.spec(id)->summary, QStringLiteral("My port branch"));
    QCOMPARE(s.runners.spec(id)->repo, QStringLiteral("SavageCore/VIctory-NVIDIA"));

    RunnersPage runners(s);
    runners.resize(1280, 800);
    runners.show();
    QVERIFY(visibleTexts(&runners).contains(QStringLiteral("My port branch")));

    QVERIFY2(s.runners.setCustomSummary(id, QStringLiteral("  Water build  "), &error), qPrintable(error));
    QCOMPARE(s.runners.spec(id)->summary, QStringLiteral("Water build"));
    QVERIFY(visibleTexts(&runners).contains(QStringLiteral("Water build")));

    QVERIFY2(s.runners.setCustomSummary(id, QString(), &error), qPrintable(error));
    QCOMPARE(s.runners.spec(id)->summary, CustomRunner::defaultLocalSummary());
    QVERIFY2(s.runners.setCustomSummary(id, QStringLiteral("Water build"), &error), qPrintable(error));
    {
        Services again;
        QCOMPARE(again.runners.spec(id)->summary, QStringLiteral("Water build"));
    }
    QString refused;
    QVERIFY(!s.runners.setCustomSummary(QStringLiteral("xsemu"), QStringLiteral("x"), &refused));
    QVERIFY(!refused.isEmpty());
    QVERIFY(!s.runners.setCustomSummary(QStringLiteral("missing"), QStringLiteral("x"), &refused));
}

void TestCustomRunner::rebuildInstalledCustomRunnerInPlace()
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
    const QString extension = QFileInfo(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS)).suffix();
    for (const QString& tool : {QStringLiteral("git"), QStringLiteral("cargo")}) {
        const QString path = dir.filePath(extension.isEmpty() ? tool : tool + QLatin1Char('.') + extension);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), path));
        QVERIFY(QFile::setPermissions(path, QFile::permissions(path) | QFile::ExeOwner));
    }
    // a valid local Victory checkout matching the data below, tables included so no fetch runs
    const QString folder = dir.filePath(QStringLiteral("VIctory-NVIDIA"));
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/.git")));
    QFile config(folder + QStringLiteral("/.git/config"));
    QVERIFY(config.open(QIODevice::WriteOnly | QIODevice::Text));
    QVERIFY(config.write("[remote \"origin\"]\n\turl = https://github.com/SavageCore/VIctory-NVIDIA.git\n") > 0);
    config.close();
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/apps/victory/src")));
    QVERIFY(QDir().mkpath(folder + QStringLiteral("/crates/victory-formats/src")));
    const auto writeFile = [&](const QString& rel, const QByteArray& text) {
        QFile f(folder + QLatin1Char('/') + rel);
        return f.open(QIODevice::WriteOnly | QIODevice::Truncate) && f.write(text) == text.size();
    };
    QVERIFY(writeFile(QStringLiteral("Cargo.toml"), "[workspace]\n"));
    QVERIFY(writeFile(QStringLiteral("Cargo.lock"), "# lock\n"));
    QVERIFY(writeFile(QStringLiteral("apps/victory/Cargo.toml"), "[package]\nname = \"victory\"\n"));
    QVERIFY(writeFile(QStringLiteral("apps/victory/src/main.rs"),
                       "fn main() {\n    enum Cli {\n        Play { game: String },\n        Warm { paths: Vec<String> },\n        GetD3d12,\n    }\n}\n"));
    QVERIFY(writeFile(QStringLiteral("crates/victory-formats/Cargo.toml"), "[package]\nname = \"victory-formats\"\n"));
    QVERIFY(writeFile(QStringLiteral("crates/victory-formats/src/bcpack-tables.bin"), QByteArray()));
    QJsonObject data{{QStringLiteral("needsTables"), false},
                     {QStringLiteral("precache"), QStringLiteral("warm")},
                     {QStringLiteral("play"), true},
                     {QStringLiteral("summary"), QStringLiteral("My port branch")}};
    const auto made = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, data);
    QVERIFY(made);
    const QString id = made->id;
    Services s;
    QSignalSpy finished(&s.runners, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(s.runners.buildCustomLocal(QStringLiteral("VIctory-NVIDIA"), folder, data, &error), qPrintable(error));
    QTRY_COMPARE_WITH_TIMEOUT(finished.count(), 1, 20000);
    QVERIFY2(finished.first().at(1).toBool(), qPrintable(finished.first().at(2).toString()));
    QVERIFY(s.runners.isRunnable(id));

    // Play runs what the first build installed; Rebuild builds the folder again in place.
    RunnersPage runners(s);
    runners.resize(1280, 800);
    runners.show();
    auto* rebuild = runners.findChild<Button*>(QStringLiteral("rebuild-") + id);
    QVERIFY(rebuild && rebuild->isVisibleTo(&runners) && rebuild->isEnabled());
    rebuild->click();
    QTRY_COMPARE_WITH_TIMEOUT(finished.count(), 2, 20000);
    QVERIFY2(finished.at(1).at(1).toBool(), qPrintable(finished.at(1).at(2).toString()));
    QVERIFY(s.runners.isRunnable(id));

    // a checkout whose Cargo binary changed since the last build rebuilds under the new name
    QVERIFY(writeFile(QStringLiteral("apps/victory/Cargo.toml"), "[package]\nname = \"victory\"\n\n[[bin]]\nname = \"renamed\"\n"));
    rebuild = runners.findChild<Button*>(QStringLiteral("rebuild-") + id);
    QVERIFY(rebuild && rebuild->isVisibleTo(&runners) && rebuild->isEnabled());
    rebuild->click();
    QTRY_COMPARE_WITH_TIMEOUT(finished.count(), 3, 20000);
    QVERIFY2(finished.at(2).at(1).toBool(), qPrintable(finished.at(2).at(2).toString()));
    QCOMPARE(s.runners.spec(id)->executable, QStringLiteral("renamed.exe"));
    QVERIFY(s.runners.isRunnable(id));
}

void TestCustomRunner::rebuildWarmStepUsesFullArguments()
{
    // A Play-based local runner pre-caches with `warm --used`; rebuilding it warms every
    // known pipeline again instead, including ones earlier runs already made.
    QJsonObject data{{QStringLiteral("needsTables"), false},
                     {QStringLiteral("precache"), QStringLiteral("warm")},
                     {QStringLiteral("play"), true}};
    const auto spec = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), QStringLiteral("C:/fake"), data);
    QVERIFY(spec);
    QCOMPARE(spec->precache.size(), 2);
    QCOMPARE(spec->precache.at(0).argsFor(false),
             (QStringList{QStringLiteral("shaders"), QStringLiteral("--jobs"), QStringLiteral("{jobs}"), QStringLiteral("{gameDir}")}));
    QVERIFY(spec->precache.at(0).rebuildArgs.isEmpty());
    const QStringList full{QStringLiteral("warm"), QStringLiteral("--again"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")};
    QCOMPARE(spec->precache.at(1).rebuildArgs, full);
    QCOMPARE(spec->precache.at(1).argsFor(true), full);
    QCOMPARE(spec->precache.at(1).argsFor(false),
             (QStringList{QStringLiteral("warm"), QStringLiteral("--used"), QStringLiteral("--jobs"), QStringLiteral("{jobs}")}));
    const auto tokens = spec->tokens(QString(), QString(), QString(), QStringLiteral("lockhart"), 0);
    QCOMPARE(spec->processEnvironment(tokens, {}, false).value(QStringLiteral("VICTORY_WARMUP_RESTART")), QStringLiteral("0"));
}

void TestCustomRunner::rebuildPrecacheRunsEveryStep()
{
#ifndef Q_OS_WIN
    QSKIP("Adding custom runners requires Windows.");
#endif
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QByteArray oldPath = qgetenv("PATH");
    const auto restore = qScopeGuard([&] { qputenv("PATH", oldPath); });
    const QByteArray oldBuild = qgetenv("XSEMU_WINDOWS_BUILD");
    const auto restoreBuild = qScopeGuard([&] {
        if (oldBuild.isEmpty())
            qunsetenv("XSEMU_WINDOWS_BUILD");
        else
            qputenv("XSEMU_WINDOWS_BUILD", oldBuild);
    });
    qputenv("XSEMU_WINDOWS_BUILD", "19045");
    QStandardPaths::setTestModeEnabled(true);
    qputenv("XSEMU_LAUNCHER_DATA", dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DATA_ROOT", dir.filePath(QStringLiteral("core")).toUtf8());
    qputenv("XCL_DXIL_CACHE", dir.filePath(QStringLiteral("cache")).toUtf8());
    qputenv("PATH", dir.path().toUtf8() + QDir::listSeparator().toLatin1() + oldPath);
    Theme::instance().install(*qApp);
    const QString extension = QFileInfo(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS)).suffix();
    for (const QString& tool : {QStringLiteral("git"), QStringLiteral("cargo")}) {
        const QString path = dir.filePath(extension.isEmpty() ? tool : tool + QLatin1Char('.') + extension);
        QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), path));
        QVERIFY(QFile::setPermissions(path, QFile::permissions(path) | QFile::ExeOwner));
    }
    const QString folder = dir.filePath(QStringLiteral("VIctory-NVIDIA"));
    QVERIFY(writeVictoryFolder(folder));
    QJsonObject data{{QStringLiteral("needsTables"), false},
                     {QStringLiteral("precache"), QStringLiteral("warm")},
                     {QStringLiteral("play"), true},
                     {QStringLiteral("summary"), QStringLiteral("My port branch")}};
    const auto made = CustomRunner::victoryLocal(QStringLiteral("VIctory-NVIDIA"), folder, data);
    QVERIFY(made);
    const QString id = made->id;
    Services s;
    s.settings.setArtLookups(false);
    QVERIFY(DevFixtures::materialize(QStringLiteral(XSEMU_FIXTURES_DIR "/games"), dir.filePath(QStringLiteral("games"))));
    s.settings.setGameFolders({dir.filePath(QStringLiteral("games"))});
    s.library.rescanNow();
    QVERIFY(!s.library.games().isEmpty());
    const Game game = s.library.games().first();
    s.settings.setDefaultRunner(id);
    QSignalSpy installed(&s.runners, &RunnerManager::installFinished);
    QString error;
    QVERIFY2(s.runners.buildCustomLocal(QStringLiteral("VIctory-NVIDIA"), folder, data, &error), qPrintable(error));
    QTRY_COMPARE_WITH_TIMEOUT(installed.count(), 1, 20000);
    QVERIFY2(installed.first().at(1).toBool(), qPrintable(installed.first().at(2).toString()));
    QVERIFY(s.runners.isRunnable(id));
    // Installing fetched the Direct3D runtime the build needs: the log names the fetch,
    // and the file sits beside the installed program.
    {
        QFile log(s.runners.installLogPath(id));
        QVERIFY(log.open(QIODevice::ReadOnly));
        QVERIFY(QString::fromUtf8(log.readAll()).contains(QStringLiteral("Fetching the Direct3D 12 runtime")));
    }
    const QString runtimeRel = s.runners.spec(id)->runtimeFile;
    QVERIFY(!runtimeRel.isEmpty());
    QVERIFY(QFileInfo::exists(QDir(s.runners.spec(id)->installDir()).filePath(runtimeRel)));
    // The idle runner card offers Play and the rebuild menu before any pre-cache is started.
    {
        WarmupPage page(s);
        page.resize(1280, 800);
        page.show();
        auto* play = page.findChild<Button*>(QStringLiteral("play"));
        auto* playMenu = page.findChild<Button*>(QStringLiteral("playMenu"));
        auto* playSplit = page.findChild<QWidget*>(QStringLiteral("playSplit"));
        QVERIFY(play && playMenu && playSplit);
        QTRY_VERIFY(playSplit->isVisibleTo(&page));
        QTRY_VERIFY(play->isVisibleTo(&page));
        QTRY_VERIFY(playMenu->isVisibleTo(&page));
        QTRY_COMPARE(play->geometry().right() + 1, playMenu->geometry().left());
        for (const Button* button : page.findChildren<Button*>())
            QVERIFY(!(button->isVisibleTo(&page) && button->text().startsWith(QStringLiteral("Pre-cache"))));
    }
    // An incremental pass finds nothing waiting and records no work.
    {
        QVERIFY2(s.warmup.start(false, game, &error), qPrintable(error));
        QTRY_COMPARE_WITH_TIMEOUT(s.settings.recentWarmups().size(), 1, 20000);
        QVERIFY(s.settings.recentWarmups().last().result == WarmupRun::Result::NothingToBuild);
        QFile log(WarmupController::logPath());
        QVERIFY(log.open(QIODevice::ReadOnly));
        QVERIFY(!QString::fromUtf8(log.readAll()).contains(QStringLiteral("10 pipelines known")));
    }
    // A rebuild runs every step, including the warm one, and finishes what it built.
    {
        QVERIFY2(s.warmup.start(true, game, &error), qPrintable(error));
        QTRY_COMPARE_WITH_TIMEOUT(s.settings.recentWarmups().size(), 2, 20000);
        const WarmupRun run = s.settings.recentWarmups().first();
        QVERIFY2(run.result == WarmupRun::Result::Finished, qPrintable(run.message));
        QVERIFY(run.full);
        QCOMPARE(run.done, 10);
        QCOMPARE(run.total, 10);
        QFile log(WarmupController::logPath());
        QVERIFY(log.open(QIODevice::ReadOnly));
        QVERIFY(QString::fromUtf8(log.readAll()).contains(QStringLiteral("10 pipelines known")));

        WarmupPage page(s);
        page.resize(1280, 800);
        page.show();
        auto* play = page.findChild<Button*>(QStringLiteral("play"));
        auto* playMenu = page.findChild<Button*>(QStringLiteral("playMenu"));
        auto* playSplit = page.findChild<QWidget*>(QStringLiteral("playSplit"));
        QVERIFY(play && playMenu && playSplit);
        QTRY_VERIFY(playSplit->isVisibleTo(&page));
        QTRY_VERIFY(play->isVisibleTo(&page));
        QTRY_VERIFY(playMenu->isVisibleTo(&page));
        QTRY_COMPARE(play->geometry().right() + 1, playMenu->geometry().left());
        for (const Button* button : page.findChildren<Button*>())
            QVERIFY(!(button->isVisibleTo(&page) && button->text().startsWith(QStringLiteral("Pre-cache"))));
    }
}

void TestCustomRunner::releaseRunnerFetchesD3d12Runtime()
{
#ifndef Q_OS_WIN
    QSKIP("The prebuilt Windows runner installs its Agility runtime on Windows 10.");
#endif
    QTemporaryDir dir;
    QVERIFY(dir.isValid());
    const QByteArray oldRunners = qgetenv("XSEMU_RUNNERS_DIR");
    const QByteArray oldBuild = qgetenv("XSEMU_WINDOWS_BUILD");
    const auto restore = qScopeGuard([&] {
        if (oldRunners.isEmpty())
            qunsetenv("XSEMU_RUNNERS_DIR");
        else
            qputenv("XSEMU_RUNNERS_DIR", oldRunners);
        if (oldBuild.isEmpty())
            qunsetenv("XSEMU_WINDOWS_BUILD");
        else
            qputenv("XSEMU_WINDOWS_BUILD", oldBuild);
    });
    qputenv("XSEMU_RUNNERS_DIR", dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XSEMU_WINDOWS_BUILD", "19045");
    const QString asset = dir.filePath(QStringLiteral("victory.exe"));
    QVERIFY(QFile::copy(QStringLiteral(XSEMU_FAKE_CUSTOM_TOOLS), asset));
    QVERIFY(QFile::setPermissions(asset, QFile::permissions(asset) | QFile::ExeOwner));
    QFile payload(asset);
    QVERIFY(payload.open(QIODevice::ReadOnly));
    const QByteArray bytes = payload.readAll();
    payload.close();

    RunnerSpec spec;
    spec.id = QStringLiteral("release-d3d12-fixture");
    spec.name = QStringLiteral("Release D3D12 fixture");
    spec.install = RunnerSpec::Install::ReleaseAsset;
    spec.releaseTag = QStringLiteral("v1");
    spec.assetName = QStringLiteral("victory.exe");
    spec.assetUrl = QUrl::fromLocalFile(asset).toString();
    spec.assetSha256 = QString::fromLatin1(QCryptographicHash::hash(bytes, QCryptographicHash::Sha256).toHex());
    spec.executable = spec.assetName;
    spec.runtimeFile = QStringLiteral("D3D12/D3D12Core.dll");
    spec.runtimeFetchArgs = {QStringLiteral("get-d3d12")};

    RunnerInstall installer(spec);
    QSignalSpy finished(&installer, &RunnerInstall::finished);
    installer.start();
    QVERIFY(finished.count() == 1 || finished.wait(20000));
    QVERIFY2(finished.first().at(0).toBool(), qPrintable(finished.first().at(1).toString()));
    QVERIFY(QFileInfo::exists(QDir(spec.installDir()).filePath(spec.runtimeFile)));
    QFile log(RunnerInstall::logPath(spec.id));
    QVERIFY(log.open(QIODevice::ReadOnly));
    QVERIFY(QString::fromUtf8(log.readAll()).contains(QStringLiteral("Fetching the Direct3D 12 runtime")));
}

QTEST_MAIN(TestCustomRunner)
#include "tst_customrunner.moc"
