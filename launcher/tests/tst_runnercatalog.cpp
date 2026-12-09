// The runner catalog (runners/catalog.json): what a document must hold to be used, which entries are
// left out and why, the saved copy and the built-in fallback, and a fetch replacing the list in use.

#include "AppSettings.h"
#include "Paths.h"
#include "Runner.h"
#include "RunnerCatalog.h"
#include "RunnerManager.h"

#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QScopeGuard>
#include <QSignalSpy>
#include <QTcpServer>
#include <QTcpSocket>
#include <QTemporaryDir>
#include <QTest>
#include <QUrl>

#include <algorithm>

namespace {

// Serves one body at any path, with this status, over plain http on 127.0.0.1.
class FakeServer : public QObject {
public:
    FakeServer()
    {
        m_server.listen(QHostAddress::LocalHost);
        connect(&m_server, &QTcpServer::newConnection, this, [this] {
            while (QTcpSocket* socket = m_server.nextPendingConnection()) {
                connect(socket, &QTcpSocket::readyRead, socket, [this, socket] {
                    m_buffer += socket->readAll();
                    if (!m_buffer.contains("\r\n\r\n"))
                        return;
                    m_buffer.clear();
                    ++requests;
                    socket->write("HTTP/1.1 " + QByteArray::number(status) + " X\r\n" + headers + "Content-Type: application/json\r\nContent-Length: "
                                  + QByteArray::number(body.size()) + "\r\nConnection: close\r\n\r\n" + body);
                    socket->disconnectFromHost();
                });
                connect(socket, &QTcpSocket::disconnected, socket, &QObject::deleteLater);
            }
        });
    }
    QUrl url() const { return QUrl(QStringLiteral("http://127.0.0.1:%1/runners/catalog.json").arg(m_server.serverPort())); }

    int status = 200;
    QByteArray headers;
    QByteArray body;
    int requests = 0;

private:
    QTcpServer m_server;
    QByteArray m_buffer;
};

QByteArray readFile(const QString& path)
{
    QFile f(path);
    return f.open(QIODevice::ReadOnly) ? f.readAll() : QByteArray();
}

void writeFile(const QString& path, const QByteArray& bytes)
{
    QDir().mkpath(QFileInfo(path).absolutePath());
    QFile f(path);
    QVERIFY(f.open(QIODevice::WriteOnly | QIODevice::Truncate));
    f.write(bytes);
}

QJsonObject releaseRunner(const QString& id, const QString& tag = QStringLiteral("v1.0.0"))
{
    return QJsonObject{{QStringLiteral("id"), id},
                       {QStringLiteral("name"), QStringLiteral("Runner ") + id},
                       {QStringLiteral("summary"), QStringLiteral("A test runner.")},
                       {QStringLiteral("licence"), QStringLiteral("MIT")},
                       {QStringLiteral("repo"), QStringLiteral("owner/") + id},
                       {QStringLiteral("install"), QStringLiteral("release")},
                       {QStringLiteral("releaseTag"), tag},
                       {QStringLiteral("assetName"), id + QStringLiteral(".zip")},
                       {QStringLiteral("assetSha256"), QString(64, QLatin1Char('a'))},
                       {QStringLiteral("executable"), id + QStringLiteral(".exe")},
                       {QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("supported")}}},
                       {QStringLiteral("environment"), QJsonArray{QStringLiteral("B_SECOND=2"), QStringLiteral("A_FIRST={runnerDir}/x=y")}}};
}

QByteArray document(const QJsonArray& runners, int schemaVersion = RunnerCatalog::kSchemaVersion)
{
    return QJsonDocument(QJsonObject{{QStringLiteral("schemaVersion"), schemaVersion}, {QStringLiteral("runners"), runners}}).toJson();
}

QJsonObject with(QJsonObject o, const QString& key, const QJsonValue& value)
{
    if (value.isUndefined())
        o.remove(key);
    else
        o.insert(key, value);
    return o;
}

}

class TestRunnerCatalog : public QObject {
    Q_OBJECT
private slots:
    void initTestCase();
    void init();
    void theBuiltInCatalogIsTheRepositoryFileWhole();
    void aDocumentOfAnotherSchemaVersionOrNotJsonIsNotUsed();
    void anEntryThatBreaksARuleIsLeftOutByName();
    void unknownFieldsAreIgnoredAndOrderIsKept();
    void aStartUsesTheSavedCopyElseTheBuiltInOne();
    void onlyHttpsOrThisPcIsFetched();
    void aFetchReplacesTheListSavesItAndPointersStayValid();
    void aRefusedOrFailedFetchKeepsTheList();
    void aPinMovedInTheCatalogIsOfferedWithoutALauncherRelease();
    void aBrokenInstalledVersionIsOfferedThePinAndNeverRepaired();
    void aVersionChangeEmptiesOnlyTheDeclaredFoldersAndNeverFollowsALink();
    void aFetchedListThatLeavesRunnersOutKeepsThem();
    void aRedirectIsHeldToTheSameRule();
    void mirrorsAreReadAndABrokenOneLeavesTheEntryOut();
    void aFailingAddressHandsTheFetchToTheNext();
    void everyAddressFailingKeepsTheListAndNamesEach();
    void theCommunityMirrorIsShownByItsName();
    void whatPeopleSeeOfABuiltInRunnerNeverShowsTheMirrorsHost();
    void aSourceIsReadAndAnEntryWithoutOneIsFromItsRepository();
    void eachBuiltInRunnerSaysWhereItComesFromAndNeverNamesTheDownloadMirror();
    void setupStepsKeysAndRunnerArgumentsAreReadAndABrokenStepLeavesTheEntryOut();
    void theLinuxBlockIsReadAndForLinuxAppliesIt();

private:
    QTemporaryDir m_dir;
    FakeServer m_server;
};

void TestRunnerCatalog::initTestCase()
{
    QVERIFY(m_dir.isValid());
    qputenv("XSEMU_LAUNCHER_DATA", m_dir.filePath(QStringLiteral("launcher")).toUtf8());
    qputenv("XSEMU_RUNNERS_DIR", m_dir.filePath(QStringLiteral("runners")).toUtf8());
    qputenv("XCL_DATA_ROOT", m_dir.filePath(QStringLiteral("xcl")).toUtf8());
    qputenv("XSEMU_GITHUB_API", "http://127.0.0.1:9");
    qunsetenv("XSEMU_EMULATOR");
    qunsetenv("XSEMU_RUNNER_FEED");
}

void TestRunnerCatalog::init()
{
    QFile::remove(RunnerCatalog::cachePath());
    m_server.status = 200;
    m_server.body.clear();
    m_server.headers.clear();
}

void TestRunnerCatalog::theBuiltInCatalogIsTheRepositoryFileWhole()
{
    const QByteArray file = readFile(QStringLiteral(XSEMU_RUNNER_CATALOG_FILE));
    QVERIFY(!file.isEmpty());
    QCOMPARE(RunnerCatalog::builtIn(), file);
    const RunnerCatalog built = RunnerCatalog::parse(file);
    QVERIFY2(built.usable(), qPrintable(built.error));
    QVERIFY2(built.skipped.isEmpty(), qPrintable(built.skipped.join(QLatin1Char('\n'))));
    QCOMPARE(built.runners.size(), QJsonDocument::fromJson(file).object().value(QStringLiteral("runners")).toArray().size());
    for (const QString& id : {QStringLiteral("larp-amd"), QStringLiteral("darner"), QStringLiteral("victory-lite"), QStringLiteral("sandbar")})
        QVERIFY2(std::any_of(built.runners.begin(), built.runners.end(), [&id](const RunnerSpec& r) { return r.id == id; }), qPrintable(id));
}

void TestRunnerCatalog::aDocumentOfAnotherSchemaVersionOrNotJsonIsNotUsed()
{
    const QJsonArray one{releaseRunner(QStringLiteral("one"))};
    const RunnerCatalog newer = RunnerCatalog::parse(document(one, RunnerCatalog::kSchemaVersion + 1));
    QVERIFY(!newer.usable());
    QVERIFY2(newer.error.contains(QStringLiteral("needs a newer launcher")), qPrintable(newer.error));
    QVERIFY(newer.runners.isEmpty());
    QVERIFY(!RunnerCatalog::parse(document(one, 0)).usable());
    QVERIFY(!RunnerCatalog::parse(R"({"runners": []})").usable());
    QVERIFY(!RunnerCatalog::parse(R"({"schemaVersion": "1", "runners": []})").usable());
    QVERIFY(!RunnerCatalog::parse(R"({"schemaVersion": 1, "runners": {}})").usable());
    QVERIFY(!RunnerCatalog::parse("<html>rate limited</html>").usable());
    QVERIFY(!RunnerCatalog::parse("[]").usable());
    QVERIFY(!RunnerCatalog::parse(QByteArray()).usable());
    // nothing it can use would take every runner away: not used either
    const RunnerCatalog empty = RunnerCatalog::parse(document({}));
    QVERIFY(!empty.usable());
    QVERIFY2(empty.error.contains(QStringLiteral("no runners")), qPrintable(empty.error));
    const RunnerCatalog allBad = RunnerCatalog::parse(document({with(releaseRunner(QStringLiteral("a")), QStringLiteral("embed"), QStringLiteral("newmode")),
                                                                with(releaseRunner(QStringLiteral("b")), QStringLiteral("embed"), QStringLiteral("newmode"))}));
    QVERIFY(!allBad.usable());
    QVERIFY2(allBad.error.contains(QStringLiteral("none of its 2 entries")), qPrintable(allBad.error));
    QVERIFY(RunnerCatalog::parse(document(one)).usable());
}

void TestRunnerCatalog::anEntryThatBreaksARuleIsLeftOutByName()
{
    const QJsonObject good = releaseRunner(QStringLiteral("good"));
    const QList<QPair<QJsonObject, QString>> bad = {
        {with(releaseRunner(QStringLiteral("short-sha")), QStringLiteral("assetSha256"), QStringLiteral("abc")), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("upper-sha")), QStringLiteral("assetSha256"), QString(64, QLatin1Char('A'))), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("no-sha")), QStringLiteral("assetSha256"), QJsonValue::Undefined), QStringLiteral("assetSha256")},
        {with(releaseRunner(QStringLiteral("plain-http")), QStringLiteral("assetUrl"), QStringLiteral("http://example.com/{tag}/a.zip")), QStringLiteral("https")},
        {with(releaseRunner(QStringLiteral("http-forge")), QStringLiteral("forge"), QStringLiteral("http://git.example.com")), QStringLiteral("https")},
        {with(with(with(releaseRunner(QStringLiteral("http-clone")), QStringLiteral("install"), QStringLiteral("source")), QStringLiteral("commit"),
                   QString(40, QLatin1Char('b'))),
              QStringLiteral("remotes"), QJsonArray{QStringLiteral("git://example.com/a.git")}),
         QStringLiteral("https")},
        {with(releaseRunner(QStringLiteral("no-exe")), QStringLiteral("executable"), QJsonValue::Undefined), QStringLiteral("executable")},
        {with(releaseRunner(QStringLiteral("escapes")), QStringLiteral("executable"), QStringLiteral("../../evil.exe")), QStringLiteral("outside")},
        {with(releaseRunner(QStringLiteral("absolute")), QStringLiteral("executable"), QStringLiteral("C:/Windows/evil.exe")), QStringLiteral("outside")},
        {with(releaseRunner(QStringLiteral("inner-escape")), QStringLiteral("fileSha256"), QJsonObject{{QStringLiteral("../x.exe"), QString(64, QLatin1Char('c'))}}), QStringLiteral("fileSha256")},
        {with(releaseRunner(QStringLiteral("odd-install")), QStringLiteral("install"), QStringLiteral("magic")), QStringLiteral("magic")},
        {with(releaseRunner(QStringLiteral("odd-stop")), QStringLiteral("stop"), QStringLiteral("politely")), QStringLiteral("politely")},
        {with(releaseRunner(QStringLiteral("number-name")), QStringLiteral("name"), 7), QStringLiteral("name")},
        {with(releaseRunner(QStringLiteral("odd-env")), QStringLiteral("environment"), QJsonArray{QStringLiteral("NOEQUALS")}), QStringLiteral("NAME=value")},
        {with(releaseRunner(QStringLiteral("short-commit")), QStringLiteral("install"), QStringLiteral("source")), QStringLiteral("source build")},
        {with(releaseRunner(QStringLiteral("Bad Id")), QStringLiteral("id"), QStringLiteral("Bad Id")), QStringLiteral("id")},
        {with(releaseRunner(QStringLiteral("config-out")), QStringLiteral("configFile"), QStringLiteral("{runnerDir}/../../Startup/x.cmd")), QStringLiteral("configFile")},
        {with(releaseRunner(QStringLiteral("config-abs")), QStringLiteral("configFile"), QStringLiteral("C:/Users/x.toml")), QStringLiteral("configFile")},
        {with(releaseRunner(QStringLiteral("cache-out")), QStringLiteral("cacheDir"), QStringLiteral("{gameDir}/cache")), QStringLiteral("cacheDir")},
        {with(releaseRunner(QStringLiteral("broken-pin")), QStringLiteral("brokenVersions"), QJsonArray{QStringLiteral("V1.0.0")}), QStringLiteral("brokenVersions names the pinned")},
        {with(releaseRunner(QStringLiteral("broken-empty")), QStringLiteral("brokenVersions"), QJsonArray{QString()}), QStringLiteral("brokenVersions")},
        {with(releaseRunner(QStringLiteral("clear-out")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{runnerDir}/../NVIDIA/DXCache")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-abs")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("C:/Users/x/AppData/Local/larp")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-root")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{runnerDir}/.")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-install")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{installDir}/./")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-short")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{runnerDir}/RUNNER~1.JSO")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-stream")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{runnerDir}/app::$INDEX_ALLOCATION")}),
         QStringLiteral("clearOnVersionChange")},
        {with(releaseRunner(QStringLiteral("clear-dot")), QStringLiteral("clearOnVersionChange"), QJsonArray{QStringLiteral("{runnerDir}/app.")}),
         QStringLiteral("clearOnVersionChange")},
        {with(with(releaseRunner(QStringLiteral("broken-retired")), QStringLiteral("brokenVersions"), QJsonArray{QStringLiteral("v0.9.0")}), QStringLiteral("replacedBy"),
              QStringLiteral("good")),
         QStringLiteral("replaced runner")},
        {with(releaseRunner(QStringLiteral("config-value")), QStringLiteral("configPaths"),
              QJsonArray{QJsonObject{{QStringLiteral("key"), QStringLiteral("x")}, {QStringLiteral("value"), QStringLiteral("C:/Windows")}, {QStringLiteral("create"), true}}}),
         QStringLiteral("value")},
        {with(releaseRunner(QStringLiteral("config-key")), QStringLiteral("configPaths"),
              QJsonArray{QJsonObject{{QStringLiteral("key"), QStringLiteral("x\n[run]")}, {QStringLiteral("value"), QStringLiteral("{gameDir}")}}}),
         QStringLiteral("key")},
        {with(releaseRunner(QStringLiteral("carry-out")), QStringLiteral("carrySettings"),
              QJsonArray{QJsonObject{{QStringLiteral("fromRunner"), QStringLiteral("../..")}, {QStringLiteral("fromFile"), QStringLiteral("a.txt")},
                                     {QStringLiteral("toFile"), QStringLiteral("b.txt")}, {QStringLiteral("oldPrefix"), QStringLiteral("A_")}, {QStringLiteral("newPrefix"), QStringLiteral("B_")}}}),
         QStringLiteral("fromRunner")},
        {with(releaseRunner(QStringLiteral("odd-tool")), QStringLiteral("toolchains"), QJsonArray{QStringLiteral("zig")}), QStringLiteral("zig")},
        {with(releaseRunner(QStringLiteral("good")), QStringLiteral("name"), QStringLiteral("A second good")), QStringLiteral("taken")},
    };
    QJsonArray runners{good};
    for (const auto& [entry, why] : bad)
        runners << entry;
    runners << QStringLiteral("not an object");
    // the launcher's own ids: the protocol Core's, and the shape it gives runners a player adds
    QJsonArray withOwn = runners;
    withOwn << releaseRunner(QStringLiteral("xsemu")) << releaseRunner(QStringLiteral("custom-0123456789abcdef0123"));
    const RunnerCatalog c = RunnerCatalog::parse(document(runners));
    QVERIFY2(c.usable(), qPrintable(c.error));
    QCOMPARE(c.runners.size(), 1);
    QCOMPARE(c.runners.first().id, QStringLiteral("good"));
    QCOMPARE(c.skipped.size(), bad.size() + 1);
    for (int i = 0; i < bad.size(); ++i) {
        const QString id = bad.at(i).first.value(QStringLiteral("id")).toString();
        QVERIFY2(c.skipped.at(i).startsWith(id + QStringLiteral(": ")), qPrintable(c.skipped.at(i)));
        QVERIFY2(c.skipped.at(i).contains(bad.at(i).second), qPrintable(c.skipped.at(i)));
    }
    QVERIFY2(c.skipped.last().startsWith(QStringLiteral("entry %1: ").arg(runners.size())), qPrintable(c.skipped.last()));
    const RunnerCatalog own = RunnerCatalog::parse(document(withOwn));
    QCOMPARE(own.runners.size(), 1);
    QVERIFY2(own.skipped.at(own.skipped.size() - 2).startsWith(QStringLiteral("xsemu: the id is the launcher's own")), qPrintable(own.skipped.join(QLatin1Char('\n'))));
    QVERIFY2(own.skipped.last().startsWith(QStringLiteral("custom-0123456789abcdef0123: the id is the launcher's own")), qPrintable(own.skipped.last()));
    // the runners' own config paths are fine: {gameDir} named, a folder of the runner's made
    const QJsonArray paths{QJsonObject{{QStringLiteral("key"), QStringLiteral("game_dir")}, {QStringLiteral("value"), QStringLiteral("{gameDir}")}},
                           QJsonObject{{QStringLiteral("key"), QStringLiteral("cache_dir")}, {QStringLiteral("value"), QStringLiteral("{runnerDir}/cache")}, {QStringLiteral("create"), true}}};
    QJsonObject fine = with(with(releaseRunner(QStringLiteral("fine")), QStringLiteral("configPaths"), paths), QStringLiteral("configFile"), QStringLiteral("{runnerDir}/data/v.toml"));
    QVERIFY(RunnerCatalog::parse(document({fine})).skipped.isEmpty());
}

void TestRunnerCatalog::unknownFieldsAreIgnoredAndOrderIsKept()
{
    QJsonObject entry = releaseRunner(QStringLiteral("future"));
    entry.insert(QStringLiteral("someFieldFromLater"), QJsonObject{{QStringLiteral("x"), 1}});
    entry.insert(QStringLiteral("comments"), QJsonArray{QStringLiteral("for maintainers")});
    const RunnerCatalog c = RunnerCatalog::parse(document({entry}));
    QVERIFY(c.skipped.isEmpty());
    QCOMPARE(c.runners.size(), 1);
    const RunnerSpec& r = c.runners.first();
    QCOMPARE(r.install, RunnerSpec::Install::ReleaseAsset);
    QCOMPARE(r.downloadUrl(), QStringLiteral("https://github.com/owner/future/releases/download/v1.0.0/future.zip"));
    // the file's order, and a value may hold '='
    QCOMPARE(r.environment, (QList<QPair<QString, QString>>{{QStringLiteral("B_SECOND"), QStringLiteral("2")},
                                                            {QStringLiteral("A_FIRST"), QStringLiteral("{runnerDir}/x=y")}}));
    QCOMPARE(r.stop, RunnerSpec::Stop::CloseWindow);
    QCOMPARE(r.embed, RunnerSpec::Embed::Docked);
    QCOMPARE(r.stopGraceMs, 5000);
}

void TestRunnerCatalog::aStartUsesTheSavedCopyElseTheBuiltInOne()
{
    Runners::CatalogState state;
    QByteArray read;
    // nothing saved: the built-in list
    RunnerCatalog c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::BuiltIn);
    QCOMPARE(read, RunnerCatalog::builtIn());
    QVERIFY(state.problem.isEmpty());

    // a usable saved copy wins; an entry it leaves out keeps the built-in entry for that id
    const QByteArray saved = document({releaseRunner(QStringLiteral("saved")), with(releaseRunner(QStringLiteral("broken")), QStringLiteral("assetSha256"), QStringLiteral("x")),
                                       with(releaseRunner(QStringLiteral("larp-amd")), QStringLiteral("embed"), QStringLiteral("newmode"))});
    QVERIFY(RunnerCatalog::save(saved));
    c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::Cache);
    QVERIFY(state.at.isValid());
    QCOMPARE(read, saved);
    QCOMPARE(c.runners.size(), 2);
    QCOMPARE(c.runners.at(0).id, QStringLiteral("saved"));
    QCOMPARE(c.runners.at(1).id, QStringLiteral("larp-amd"));
    const QList<RunnerSpec> builtInList = RunnerCatalog::parse(RunnerCatalog::builtIn()).runners;
    const auto builtInLarpAmd = std::find_if(builtInList.begin(), builtInList.end(), [](const RunnerSpec& r) { return r.id == QLatin1String("larp-amd"); });
    QVERIFY(builtInLarpAmd != builtInList.end());
    QCOMPARE(c.runners.at(1).releaseTag, builtInLarpAmd->releaseTag);
    QCOMPARE(c.runners.at(1).assetSha256, builtInLarpAmd->assetSha256);
    QCOMPARE(state.skipped.size(), 2);

    // saved under another built-in list (the launcher was updated since): the built-in list, until a fetch
    writeFile(RunnerCatalog::cachePath() + QStringLiteral(".builtin"), "0123");
    c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::BuiltIn);
    QVERIFY(state.problem.isEmpty());
    QVERIFY(RunnerCatalog::save(saved));

    // one it cannot read (cut short, or of a newer schema): the built-in list, and why
    for (const QByteArray& unusable : {saved.left(saved.size() / 2), document({releaseRunner(QStringLiteral("x"))}, RunnerCatalog::kSchemaVersion + 1)}) {
        QVERIFY(RunnerCatalog::save(unusable));
        c = RunnerCatalog::atStart(&state, &read);
        QCOMPARE(state.source, RunnerCatalog::Source::BuiltIn);
        QCOMPARE(read, RunnerCatalog::builtIn());
        QVERIFY2(state.problem.contains(QStringLiteral("saved runner list could not be used")), qPrintable(state.problem));
        QVERIFY(c.runners.size() > 1);
    }
}

void TestRunnerCatalog::onlyHttpsOrThisPcIsFetched()
{
    // main on GitHub, raw first, then through GitHub's API: both are this repository's own main
    const QList<QUrl> urls = RunnerCatalog::defaultUrls();
    QCOMPARE(urls.size(), 2);
    QCOMPARE(urls.at(0).toString(), QStringLiteral("https://raw.githubusercontent.com/zortos293/XSEmu/main/runners/catalog.json"));
    QCOMPARE(urls.at(1).toString(), QStringLiteral("https://api.github.com/repos/zortos293/XSEmu/contents/runners/catalog.json?ref=main"));
    for (const QUrl& url : urls)
        QVERIFY(RunnerCatalog::urlProblem(url).isEmpty());
    QVERIFY(RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://127.0.0.1:8080/c.json"))).isEmpty());
    QVERIFY(RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://localhost/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("http://example.com/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("file:///C:/c.json"))).isEmpty());
    QVERIFY(!RunnerCatalog::urlProblem(QUrl(QStringLiteral("ftp://example.com/c.json"))).isEmpty());

    AppSettings settings(m_dir.filePath(QStringLiteral("refused.ini")));
    QCOMPARE(settings.runnerCatalogUrls(), RunnerCatalog::defaultUrls());
    settings.setRunnerCatalogUrl(QStringLiteral("http://example.com/c.json"));
    RunnerManager manager;
    manager.setSettings(&settings);
    QSignalSpy status(&manager, &RunnerManager::catalogStatusChanged);
    QVERIFY(!manager.refreshCatalog());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("https")), qPrintable(manager.catalogFetch().error()));
    QCOMPARE(status.size(), 1);
}

void TestRunnerCatalog::aFetchReplacesTheListSavesItAndPointersStayValid()
{
    const RunnerSpec* before = Runners::find(QStringLiteral("larp-amd"));
    QVERIFY(before);
    const QString beforeName = before->name;

    AppSettings settings(m_dir.filePath(QStringLiteral("fetch.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("larp-amd"), QStringLiteral("v9.0.0")), releaseRunner(QStringLiteral("brand-new")),
                              with(releaseRunner(QStringLiteral("bad")), QStringLiteral("assetUrl"), QStringLiteral("http://x/a.zip"))});
    QSignalSpy changed(&manager, &RunnerManager::catalogChanged);
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(manager.catalogFetch().fetching());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QVERIFY2(manager.catalogFetch().error().isEmpty(), qPrintable(manager.catalogFetch().error()));

    // the list in use, saved for the next start
    QCOMPARE(readFile(RunnerCatalog::cachePath()), m_server.body);
    QVERIFY(Runners::find(QStringLiteral("brand-new")));
    QVERIFY(!Runners::find(QStringLiteral("bad")));
    QVERIFY(!Runners::find(QStringLiteral("darner")));
    QCOMPARE(Runners::find(QStringLiteral("larp-amd"))->releaseTag, QStringLiteral("v9.0.0"));
    QCOMPARE(Runners::catalogState().source, RunnerCatalog::Source::Fetched);
    QCOMPARE(Runners::catalogState().skipped.size(), 1);
    QVERIFY(Runners::catalogState().skipped.first().startsWith(QStringLiteral("bad: ")));
    // every runner of the old list and the new one is shown again, the gone ones as gone
    QStringList ids;
    for (const QList<QVariant>& args : changed)
        ids << args.first().toString();
    QVERIFY(ids.contains(QStringLiteral("brand-new")));
    QVERIFY(ids.contains(QStringLiteral("darner")));
    QVERIFY(ids.contains(QStringLiteral("larp-amd")));
    // a pointer into the old list still reads the old entry
    QCOMPARE(before->name, beforeName);

    // the same document again: nothing to show again
    changed.clear();
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QVERIFY(changed.isEmpty());
}

void TestRunnerCatalog::aRefusedOrFailedFetchKeepsTheList()
{
    AppSettings settings(m_dir.filePath(QStringLiteral("refuse.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("kept"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    const QByteArray saved = readFile(RunnerCatalog::cachePath());

    // a newer schema: not used, said as a problem with the list itself
    m_server.body = document({releaseRunner(QStringLiteral("future"))}, RunnerCatalog::kSchemaVersion + 1);
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(manager.catalogFetch().rejected());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("newer launcher")), qPrintable(manager.catalogFetch().error()));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    QVERIFY(!Runners::find(QStringLiteral("future")));
    QCOMPARE(readFile(RunnerCatalog::cachePath()), saved);

    // the server failing: kept as well, said quietly
    m_server.status = 503;
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(!manager.catalogFetch().rejected());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("503")), qPrintable(manager.catalogFetch().error()));
    QVERIFY(Runners::find(QStringLiteral("kept")));
    QCOMPARE(readFile(RunnerCatalog::cachePath()), saved);
}

void TestRunnerCatalog::aPinMovedInTheCatalogIsOfferedWithoutALauncherRelease()
{
    // A runner hosted on a mirror with no repository to ask (larp) has a moved pin as its only update, and a pin compiled into
    // the launcher reached players only with a launcher release. A fetched catalog moves it at once.
    AppSettings settings(m_dir.filePath(QStringLiteral("pin.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("moved"), QStringLiteral("v1.0.0"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    const RunnerSpec* spec = manager.spec(QStringLiteral("moved"));
    QVERIFY(spec);
    writeFile(QDir(spec->installDir()).filePath(spec->executable), "installed build\n");
    writeFile(QDir(Paths::runnerDir(spec->id)).filePath(QStringLiteral("runner.json")),
              QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id}, {QStringLiteral("version"), QStringLiteral("v1.0.0")},
                                        {QStringLiteral("executable"), spec->executable}})
                  .toJson());
    QCOMPARE(manager.status(QStringLiteral("moved")).state, RunnerManager::State::Installed);

    m_server.body = document({releaseRunner(QStringLiteral("moved"), QStringLiteral("v1.1.0"))});
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    const RunnerManager::Status st = manager.status(QStringLiteral("moved"));
    QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(st.updateVersion, QStringLiteral("v1.1.0"));
    QVERIFY(!st.updateFromUpstream);
}

// A package that shipped broken is listed in brokenVersions: a copy at it is offered the pin, even from a
// version newer than the pin, and a repair never puts it back.
void TestRunnerCatalog::aBrokenInstalledVersionIsOfferedThePinAndNeverRepaired()
{
    AppSettings settings(m_dir.filePath(QStringLiteral("broken.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({with(releaseRunner(QStringLiteral("mend"), QStringLiteral("v1.1.0")), QStringLiteral("brokenVersions"),
                                   QJsonArray{QStringLiteral("v1.0.0"), QStringLiteral("v2.0.0")})});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    const RunnerSpec* spec = manager.spec(QStringLiteral("mend"));
    QVERIFY(spec);
    QCOMPARE(spec->brokenVersions, (QStringList{QStringLiteral("v1.0.0"), QStringLiteral("v2.0.0")}));
    writeFile(QDir(spec->installDir()).filePath(spec->executable), "installed build\n");
    const auto record = [&](const QString& version) {
        writeFile(QDir(Paths::runnerDir(spec->id)).filePath(QStringLiteral("runner.json")),
                  QJsonDocument(QJsonObject{{QStringLiteral("id"), spec->id}, {QStringLiteral("version"), version}, {QStringLiteral("executable"), spec->executable}})
                      .toJson());
        return manager.status(spec->id);
    };
    for (const QString& broken : {QStringLiteral("v1.0.0"), QStringLiteral("V2.0.0")}) {
        const RunnerManager::Status st = record(broken);
        QCOMPARE(st.state, RunnerManager::State::UpdateAvailable);
        QVERIFY(st.mustUpdate);
        QCOMPARE(st.updateVersion, QStringLiteral("v1.1.0"));
        QVERIFY(st.repairVersion.isEmpty());
        QVERIFY2(RunnerManager::mustUpdateReason(*spec, st).contains(QStringLiteral("Update it to v1.1.0")), qPrintable(RunnerManager::mustUpdateReason(*spec, st)));
    }
    const RunnerManager::Status pinned = record(QStringLiteral("v1.1.0"));
    QCOMPARE(pinned.state, RunnerManager::State::Installed);
    QVERIFY(!pinned.mustUpdate);
    // a version newer than the pin that is not broken is kept, as before
    const RunnerManager::Status newer = record(QStringLiteral("v1.2.0"));
    QCOMPARE(newer.state, RunnerManager::State::Installed);
    QVERIFY(!newer.mustUpdate);

    // a broken latest release upstream is never offered to a healthy copy; a healthy one still is
    FakeServer github;
    const QByteArray api = qgetenv("XSEMU_GITHUB_API");
    qputenv("XSEMU_GITHUB_API", github.url().adjusted(QUrl::RemovePath).toString().toUtf8());
    const auto restore = qScopeGuard([api] { api.isEmpty() ? qunsetenv("XSEMU_GITHUB_API") : qputenv("XSEMU_GITHUB_API", api); });
    const auto latest = [&](const QString& tag) {
        github.body = QJsonDocument(QJsonObject{{QStringLiteral("tag_name"), tag},
                                                {QStringLiteral("published_at"), QStringLiteral("2026-11-28T10:00:00Z")},
                                                {QStringLiteral("assets"), QJsonArray{QJsonObject{{QStringLiteral("name"), QStringLiteral("mend.zip")},
                                                                                                  {QStringLiteral("browser_download_url"), QStringLiteral("https://example.com/") + tag + QStringLiteral("/mend.zip")},
                                                                                                  {QStringLiteral("state"), QStringLiteral("uploaded")},
                                                                                                  {QStringLiteral("digest"), QStringLiteral("sha256:") + QString(64, QLatin1Char('b'))}}}}})
                          .toJson();
        QSignalSpy checked(&manager.updates(), &RunnerUpdate::finished);
        if (!manager.checkForUpdates() || !checked.wait(10000))
            return QString();
        return manager.updates().entry(spec->id).version();
    };
    record(QStringLiteral("v1.1.0"));
    QCOMPARE(latest(QStringLiteral("v2.0.0")), QStringLiteral("v2.0.0"));
    const RunnerManager::Status skipped = manager.status(spec->id);
    QCOMPARE(skipped.state, RunnerManager::State::Installed);
    QVERIFY(skipped.updateVersion.isEmpty());
    QCOMPARE(latest(QStringLiteral("v1.3.0")), QStringLiteral("v1.3.0"));
    const RunnerManager::Status offered = manager.status(spec->id);
    QCOMPARE(offered.state, RunnerManager::State::UpdateAvailable);
    QCOMPARE(offered.updateVersion, QStringLiteral("v1.3.0"));
    QVERIFY(offered.updateFromUpstream);
}

// clearOnVersionChange is emptied once per installed version, before its first run, and only what it
// names: a folder that is a link loses the link, never what the link points at.
void TestRunnerCatalog::aVersionChangeEmptiesOnlyTheDeclaredFoldersAndNeverFollowsALink()
{
    RunnerSpec spec = RunnerCatalog::parse(document({with(releaseRunner(QStringLiteral("tidy")), QStringLiteral("clearOnVersionChange"),
                                                          QJsonArray{QStringLiteral("{runnerDir}/cache/shaders"), QStringLiteral("{runnerDir}/cache/pipelines")})}))
                          .runners.value(0);
    QCOMPARE(spec.id, QStringLiteral("tidy"));
    const QDir dir(spec.dataDir());
    const QString elsewhere = m_dir.filePath(QStringLiteral("driver-cache"));
#ifndef Q_OS_WIN
    // a folder reached through a link in its path (the cache moved elsewhere) is left whole
    {
        RunnerSpec moved = spec;
        moved.id = QStringLiteral("tidy-moved");
        const QDir movedDir(moved.dataDir());
        const QString shared = m_dir.filePath(QStringLiteral("shared-cache"));
        writeFile(QDir(shared).filePath(QStringLiteral("shaders/x.bin")), "someone else's\n");
        QVERIFY(movedDir.mkpath(QStringLiteral(".")));
        QVERIFY(QFile::link(shared, movedDir.filePath(QStringLiteral("cache"))));
        writeFile(movedDir.filePath(QStringLiteral("runner.json")), QJsonDocument(QJsonObject{{QStringLiteral("version"), QStringLiteral("v1.0.0")}}).toJson());
        QVERIFY(moved.clearCachesOfOtherVersions().isEmpty());
        QVERIFY(QFileInfo::exists(QDir(shared).filePath(QStringLiteral("shaders/x.bin"))));
        QVERIFY(QFileInfo(movedDir.filePath(QStringLiteral("cache"))).isSymLink());

        // the same for an install folder that is a link
        RunnerSpec linked = spec;
        linked.id = QStringLiteral("tidy-linked");
        linked.clearOnVersionChange = {QStringLiteral("{installDir}/cache")};
        const QString elsewhereInstall = m_dir.filePath(QStringLiteral("elsewhere-install"));
        writeFile(QDir(elsewhereInstall).filePath(QStringLiteral("cache/y.bin")), "an install kept elsewhere\n");
        QVERIFY(QDir().mkpath(linked.dataDir()));
        QVERIFY(QFile::link(elsewhereInstall, linked.installDir()));
        writeFile(QDir(linked.dataDir()).filePath(QStringLiteral("runner.json")), QJsonDocument(QJsonObject{{QStringLiteral("version"), QStringLiteral("v1.0.0")}}).toJson());
        QVERIFY(linked.clearCachesOfOtherVersions().isEmpty());
        QVERIFY(QFileInfo::exists(QDir(elsewhereInstall).filePath(QStringLiteral("cache/y.bin"))));
    }
#endif
    writeFile(QDir(elsewhere).filePath(QStringLiteral("kept.bin")), "not the runner's\n");
    writeFile(dir.filePath(QStringLiteral("cache/shaders/a/b.bin")), "old\n");
    writeFile(dir.filePath(QStringLiteral("cache/kept/c.bin")), "kept\n");
#ifndef Q_OS_WIN
    QVERIFY(QFile::link(elsewhere, dir.filePath(QStringLiteral("cache/pipelines"))));
#endif

    // a list naming the install, the rollback copy or the launcher's records leaves them alone
    {
        RunnerSpec careless = spec;
        careless.id = QStringLiteral("tidy-careless");
        careless.clearOnVersionChange = {QStringLiteral("{runnerDir}/app"), QStringLiteral("{runnerDir}/app.old"), QStringLiteral("{runnerDir}/runner.json"),
                                         QStringLiteral("{runnerDir}/caches-version"), QStringLiteral("{installDir}/../app")};
#ifdef Q_OS_WIN
        careless.clearOnVersionChange << QStringLiteral("{runnerDir}/APP") << QStringLiteral("{runnerDir}/app. ");
#endif
        const QDir carelessDir(careless.dataDir());
        writeFile(QDir(careless.installDir()).filePath(careless.executable), "installed\n");
        writeFile(carelessDir.filePath(QStringLiteral("app.old/old.exe")), "kept for rollback\n");
        writeFile(carelessDir.filePath(QStringLiteral("runner.json")), QJsonDocument(QJsonObject{{QStringLiteral("version"), QStringLiteral("v1.0.0")}}).toJson());
        writeFile(carelessDir.filePath(QStringLiteral("caches-version")), "v0.9.0\n");
        QVERIFY(careless.clearCachesOfOtherVersions().isEmpty());
        QVERIFY(QFileInfo::exists(QDir(careless.installDir()).filePath(careless.executable)));
        QVERIFY(QFileInfo::exists(carelessDir.filePath(QStringLiteral("app.old/old.exe"))));
        QVERIFY(QFileInfo::exists(carelessDir.filePath(QStringLiteral("runner.json"))));
        QCOMPARE(readFile(carelessDir.filePath(QStringLiteral("caches-version"))).trimmed(), QByteArray("v1.0.0"));
    }

    // not installed: nothing to compare with, nothing is touched
    QVERIFY(spec.clearCachesOfOtherVersions().isEmpty());
    QVERIFY(QFileInfo::exists(dir.filePath(QStringLiteral("cache/shaders/a/b.bin"))));

    const auto installed = [&](const QString& version) {
        writeFile(dir.filePath(QStringLiteral("runner.json")), QJsonDocument(QJsonObject{{QStringLiteral("version"), version}}).toJson());
    };
    installed(QStringLiteral("v1.0.0"));
    const QString why = spec.clearCachesOfOtherVersions();
    QVERIFY2(why.isEmpty(), qPrintable(why));
    QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("cache/shaders"))));
    QVERIFY(!QFileInfo(dir.filePath(QStringLiteral("cache/pipelines"))).isSymLink() && !QFileInfo::exists(dir.filePath(QStringLiteral("cache/pipelines"))));
    QVERIFY(QFileInfo::exists(QDir(elsewhere).filePath(QStringLiteral("kept.bin"))));
    QVERIFY(QFileInfo::exists(dir.filePath(QStringLiteral("cache/kept/c.bin"))));
    QCOMPARE(readFile(dir.filePath(QStringLiteral("caches-version"))).trimmed(), QByteArray("v1.0.0"));

    // the same version again keeps what its runs made; another version empties it again
    writeFile(dir.filePath(QStringLiteral("cache/shaders/new.bin")), "made by v1.0.0\n");
    QVERIFY(spec.clearCachesOfOtherVersions().isEmpty());
    QVERIFY(QFileInfo::exists(dir.filePath(QStringLiteral("cache/shaders/new.bin"))));
    installed(QStringLiteral("v1.1.0"));
    QVERIFY(spec.clearCachesOfOtherVersions().isEmpty());
    QVERIFY(!QFileInfo::exists(dir.filePath(QStringLiteral("cache/shaders/new.bin"))));
    QCOMPARE(readFile(dir.filePath(QStringLiteral("caches-version"))).trimmed(), QByteArray("v1.1.0"));
}

void TestRunnerCatalog::aFetchedListThatLeavesRunnersOutKeepsThem()
{
    AppSettings settings(m_dir.filePath(QStringLiteral("keep.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("first"), QStringLiteral("v2.0.0")), releaseRunner(QStringLiteral("second"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    const QByteArray saved = readFile(RunnerCatalog::cachePath());

    // an entry this launcher cannot read keeps the runner it had for that id, in the list's order
    m_server.body = document({with(releaseRunner(QStringLiteral("first"), QStringLiteral("v3.0.0")), QStringLiteral("install"), QStringLiteral("newmode")),
                              releaseRunner(QStringLiteral("second"))});
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    const RunnerSpec* first = manager.spec(QStringLiteral("first"));
    QVERIFY(first);
    QCOMPARE(first->releaseTag, QStringLiteral("v2.0.0"));
    QVERIFY(manager.spec(QStringLiteral("second")));

    // a list with nothing usable would take every runner away: refused, the list and the saved copy kept
    for (const QByteArray& nothing : {document({}), document({with(releaseRunner(QStringLiteral("first")), QStringLiteral("install"), QStringLiteral("newmode"))})}) {
        const QByteArray before = readFile(RunnerCatalog::cachePath());
        m_server.body = nothing;
        done.clear();
        QVERIFY(manager.refreshCatalog());
        QVERIFY(done.wait(10000));
        QVERIFY(!done.first().at(0).toBool());
        QVERIFY(manager.catalogFetch().rejected());
        QVERIFY(manager.spec(QStringLiteral("first")));
        QVERIFY(manager.spec(QStringLiteral("second")));
        QCOMPARE(readFile(RunnerCatalog::cachePath()), before);
    }
    QVERIFY(!saved.isEmpty());
}

void TestRunnerCatalog::aRedirectIsHeldToTheSameRule()
{
    AppSettings settings(m_dir.filePath(QStringLiteral("redirect.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("before"))});
    QSignalSpy done(&manager.catalogFetch(), &RunnerCatalogFetch::finished);
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(manager.spec(QStringLiteral("before")));

    // plain http to another host would let anyone on the way swap the list
    m_server.status = 302;
    m_server.headers = "Location: http://example.com/runners/catalog.json\r\n";
    m_server.body = document({releaseRunner(QStringLiteral("swapped"))});
    done.clear();
    QVERIFY(manager.refreshCatalog());
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY2(manager.catalogFetch().error().contains(QStringLiteral("example.com")), qPrintable(manager.catalogFetch().error()));
    QVERIFY(manager.spec(QStringLiteral("before")));
    QVERIFY(!manager.spec(QStringLiteral("swapped")));
    m_server.status = 200;
    m_server.headers.clear();
}

void TestRunnerCatalog::mirrorsAreReadAndABrokenOneLeavesTheEntryOut()
{
    const QJsonArray mirrors{QJsonObject{{QStringLiteral("forge"), QStringLiteral("https://git.gtahub.st")}, {QStringLiteral("repo"), QStringLiteral("github/owner--mirrored")}},
                             QJsonObject{{QStringLiteral("repo"), QStringLiteral("someone/mirrored")}},
                             QJsonObject{{QStringLiteral("assetUrl"), QStringLiteral("https://files.example.com/{tag}/mirrored.zip")}}};
    const QJsonObject entry = with(releaseRunner(QStringLiteral("mirrored")), QStringLiteral("mirrors"), mirrors);
    const auto broken = [](const QString& id, const QJsonObject& mirror) {
        return with(releaseRunner(id), QStringLiteral("mirrors"), QJsonArray{mirror});
    };
    const QList<QPair<QJsonObject, QString>> bad = {
        {broken(QStringLiteral("http-mirror"), {{QStringLiteral("forge"), QStringLiteral("http://git.example.com")}, {QStringLiteral("repo"), QStringLiteral("a/b")}}), QStringLiteral("mirrors[].forge is not an https URL")},
        {broken(QStringLiteral("odd-repo"), {{QStringLiteral("repo"), QStringLiteral("not a repo")}}), QStringLiteral("mirrors[].repo is not owner/name")},
        {broken(QStringLiteral("forge-alone"), {{QStringLiteral("forge"), QStringLiteral("https://git.example.com")}}), QStringLiteral("a mirror needs a repo")},
        {broken(QStringLiteral("empty-mirror"), {}), QStringLiteral("a mirror needs a repo")},
        {broken(QStringLiteral("http-asset"), {{QStringLiteral("assetUrl"), QStringLiteral("http://files.example.com/{tag}/a.zip")}}), QStringLiteral("mirrors[].assetUrl is not an https URL")},
        {with(releaseRunner(QStringLiteral("not-objects")), QStringLiteral("mirrors"), QJsonArray{QStringLiteral("a/b")}), QStringLiteral("mirrors is not a list of objects")},
    };
    QJsonArray runners{entry};
    for (const auto& [e, why] : bad)
        runners << e;
    const RunnerCatalog c = RunnerCatalog::parse(document(runners));
    QVERIFY2(c.usable(), qPrintable(c.error));
    QCOMPARE(c.runners.size(), 1);
    QCOMPARE(c.skipped.size(), bad.size());
    for (int i = 0; i < bad.size(); ++i)
        QVERIFY2(c.skipped.at(i).contains(bad.at(i).second), qPrintable(c.skipped.at(i)));

    // each home in order, the pins the same in all of them
    const RunnerSpec& r = c.runners.first();
    const QList<RunnerSpec> homes = r.homes();
    QCOMPARE(homes.size(), 4);
    for (const RunnerSpec& home : homes) {
        QCOMPARE(home.assetSha256, r.assetSha256);
        QCOMPARE(home.releaseTag, r.releaseTag);
        QVERIFY(home.mirrors.isEmpty());
    }
    QCOMPARE(r.downloadUrls(), (QStringList{QStringLiteral("https://github.com/owner/mirrored/releases/download/v1.0.0/mirrored.zip"),
                                            QStringLiteral("https://git.gtahub.st/github/owner--mirrored/releases/download/v1.0.0/mirrored.zip"),
                                            QStringLiteral("https://github.com/someone/mirrored/releases/download/v1.0.0/mirrored.zip"),
                                            QStringLiteral("https://files.example.com/v1.0.0/mirrored.zip")}));
    QCOMPARE(r.labelFor(r.downloadUrls().at(1)), QStringLiteral("community mirror: github/owner--mirrored"));
    QCOMPARE(r.labelFor(r.downloadUrls().at(0)), r.sourceLabel());
    QCOMPARE(r.labelFor(r.downloadUrls().at(3)), QStringLiteral("files.example.com/v1.0.0/mirrored.zip"));
    // a source build clones its remotes, then each mirror that is not among them already
    RunnerSpec source = r;
    source.install = RunnerSpec::Install::BuildFromSource;
    source.remotes = {QStringLiteral("https://github.com/owner/mirrored.git"), QStringLiteral("https://git.gtahub.st/github/owner--mirrored.git")};
    QCOMPARE(source.fetchUrls(), (QStringList{QStringLiteral("https://github.com/owner/mirrored.git"), QStringLiteral("https://git.gtahub.st/github/owner--mirrored.git"),
                                              QStringLiteral("https://github.com/someone/mirrored.git")}));
    QCOMPARE(source.labelFor(QStringLiteral("https://github.com/someone/mirrored.git")), QStringLiteral("github.com/someone/mirrored"));
    // a remote of the runner's own is its own home, even when a mirror names the same repository
    QCOMPARE(source.labelFor(QStringLiteral("https://git.gtahub.st/github/owner--mirrored.git")), source.sourceLabel());
    // a remote of the runner's own that is under no home is still the runner's own home, not a mirror
    source.remotes.prepend(QStringLiteral("https://github.com/elsewhere/reupload.git"));
    QCOMPARE(source.labelFor(QStringLiteral("https://github.com/elsewhere/reupload.git")), source.sourceLabel());
}

void TestRunnerCatalog::aFailingAddressHandsTheFetchToTheNext()
{
    FakeServer primary;
    FakeServer mirror;
    QTcpServer closed;
    QVERIFY(closed.listen(QHostAddress::LocalHost));
    const QUrl nobody(QStringLiteral("http://127.0.0.1:%1/runners/catalog.json").arg(closed.serverPort()));
    closed.close();
    mirror.body = document({releaseRunner(QStringLiteral("from-mirror"))});
    RunnerCatalogFetch fetch;
    QSignalSpy done(&fetch, &RunnerCatalogFetch::finished);

    // the primary refusing (a DMCA block's 451, a 5xx, a document it will not use) or not there at all
    struct Case {
        int status;
        QByteArray body;
    };
    for (const Case& c : {Case{451, QByteArray()}, Case{503, QByteArray()}, Case{404, QByteArray()}, Case{200, QByteArray("<html>a login page</html>")}}) {
        primary.status = c.status;
        primary.body = c.body;
        const int before = primary.requests;
        done.clear();
        QVERIFY(fetch.fetch({primary.url(), mirror.url()}));
        QVERIFY(done.wait(10000));
        QVERIFY2(done.first().at(0).toBool(), qPrintable(fetch.error()));
        QCOMPARE(primary.requests, before + 1);
        QVERIFY2(fetch.error().isEmpty(), qPrintable(fetch.error()));
        QVERIFY(!fetch.rejected());
        QVERIFY(Runners::find(QStringLiteral("from-mirror")));
        QCOMPARE(Runners::catalogState().source, RunnerCatalog::Source::Fetched);
        QCOMPARE(Runners::catalogState().from, QStringLiteral("127.0.0.1"));
        QCOMPARE(readFile(RunnerCatalog::cachePath()), mirror.body);
    }
    done.clear();
    QVERIFY(fetch.fetch({nobody, mirror.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());

    // a primary that answers is the only address asked, and the list says it came from no mirror
    primary.status = 200;
    primary.body = document({releaseRunner(QStringLiteral("from-primary"))});
    const int mirrorAsked = mirror.requests;
    done.clear();
    QVERIFY(fetch.fetch({primary.url(), mirror.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QCOMPARE(mirror.requests, mirrorAsked);
    QVERIFY(Runners::find(QStringLiteral("from-primary")));
    QVERIFY(Runners::catalogState().from.isEmpty());

    // an address the launcher never fetches from is passed over too
    done.clear();
    QVERIFY(fetch.fetch({QUrl(QStringLiteral("http://example.com/runners/catalog.json")), mirror.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(done.first().at(0).toBool());
    QVERIFY(Runners::find(QStringLiteral("from-mirror")));
}

void TestRunnerCatalog::everyAddressFailingKeepsTheListAndNamesEach()
{
    FakeServer primary;
    FakeServer mirror;
    primary.body = document({releaseRunner(QStringLiteral("kept-list"))});
    RunnerCatalogFetch fetch;
    QSignalSpy done(&fetch, &RunnerCatalogFetch::finished);
    QVERIFY(fetch.fetch({primary.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(Runners::find(QStringLiteral("kept-list")));
    const QByteArray saved = readFile(RunnerCatalog::cachePath());

    primary.status = 451;
    mirror.status = 502;
    done.clear();
    QVERIFY(fetch.fetch({primary.url(), mirror.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY2(fetch.error().contains(QStringLiteral("451")) && fetch.error().contains(QStringLiteral("502")), qPrintable(fetch.error()));
    QVERIFY(!fetch.rejected());
    QVERIFY(Runners::find(QStringLiteral("kept-list")));
    QCOMPARE(readFile(RunnerCatalog::cachePath()), saved);

    // a list for a newer launcher at the mirror is a problem with the list itself, said as one
    mirror.status = 200;
    mirror.body = document({releaseRunner(QStringLiteral("future"))}, RunnerCatalog::kSchemaVersion + 1);
    done.clear();
    QVERIFY(fetch.fetch({primary.url(), mirror.url()}));
    QVERIFY(done.wait(10000));
    QVERIFY(!done.first().at(0).toBool());
    QVERIFY(fetch.rejected());
    QVERIFY2(fetch.error().contains(QStringLiteral("newer launcher")), qPrintable(fetch.error()));
    QVERIFY(!Runners::find(QStringLiteral("future")));

    // with no address it may fetch from, nothing starts
    done.clear();
    QVERIFY(!fetch.fetch({QUrl(QStringLiteral("http://example.com/c.json"))}));
    QCOMPARE(done.size(), 1);
    QVERIFY(!fetch.fetching());
}

// The community mirror is named for people by what it is, not by its host: its host shows only in the
// full address of a tooltip. Labels written by tools or older launchers are put the same way.
void TestRunnerCatalog::theCommunityMirrorIsShownByItsName()
{
    const QString host = QUrl(QStringLiteral("https://git.gtahub.st")).host();
    RunnerSpec r;
    r.repo = QStringLiteral("github/owner--fork");
    r.forge = QStringLiteral("https://git.gtahub.st/");
    QCOMPARE(r.forgeName(), QStringLiteral("the community mirror"));
    QCOMPARE(r.sourceLabel(), QStringLiteral("community mirror: github/owner--fork"));
    QVERIFY(r.repoUrl().contains(host)); // the address itself is unchanged
    QCOMPARE(RunnerSpec::placeLabel(QUrl(QStringLiteral("https://git.gtahub.st"))), QStringLiteral("community mirror"));
    QCOMPARE(RunnerSpec::placeLabel(QUrl(QStringLiteral("https://codeberg.org/owner/name"))), QStringLiteral("codeberg.org/owner/name"));
    QCOMPARE(RunnerSpec::forPeople(QStringLiteral("GET https://git.gtahub.st/github/a--b/releases/download/v1/b.zip (attempt 2)")),
             QStringLiteral("GET community mirror: github/a--b/releases/download/v1/b.zip (attempt 2)"));
    QCOMPARE(RunnerSpec::forPeople(QStringLiteral("fatal: unable to access 'https://GIT.GTAHUB.ST/github/a--b.git/': 404")),
             QStringLiteral("fatal: unable to access 'community mirror: github/a--b.git/': 404"));
    QCOMPARE(RunnerSpec::forPeople(QStringLiteral("git.gtahub.st/TrustNo1/Darner")), QStringLiteral("community mirror: TrustNo1/Darner"));
    QCOMPARE(RunnerSpec::forPeople(QStringLiteral("from git.gtahub.st")), QStringLiteral("from community mirror"));
    const QString untouched = QStringLiteral("GET https://github.com/owner/name and https://example.git.gtahub.st.example.org/x");
    QCOMPARE(RunnerSpec::forPeople(untouched), untouched);
}

// Every text a built-in runner shows (its card, picker, dialogs, the labels of each place it is
// fetched from) holds no address or host of the community mirror; the catalog's addresses do.
void TestRunnerCatalog::whatPeopleSeeOfABuiltInRunnerNeverShowsTheMirrorsHost()
{
    const QString host = QUrl(QStringLiteral("https://git.gtahub.st")).host();
    const QList<RunnerSpec> runners = RunnerCatalog::parse(RunnerCatalog::builtIn()).runners;
    QVERIFY(!runners.isEmpty());
    bool anyOnTheMirror = false;
    for (const RunnerSpec& r : runners) {
        QStringList shown{r.name, r.author, r.badge, r.recommendWhy, r.summary, r.note, r.disclaimer, r.buildNote, r.runtimeHint,
                          r.precacheNote, r.forgeName(), r.sourceLabel()};
        for (const RunnerSpec::Option& o : r.options)
            shown << o.label << o.description;
        for (const RunnerSpec::Setting& s : r.settings)
            shown << s.label << s.description << s.labels;
        for (const RunnerSpec::PrecacheStep& p : r.precache)
            shown << p.label << p.nothingNote;
        for (const RunnerSpec& home : r.homes())
            shown << home.sourceLabel() << home.forgeName();
        QStringList addresses = r.downloadUrls();
        if (r.install == RunnerSpec::Install::BuildFromSource)
            addresses << r.fetchUrls();
        for (const RunnerSpec::Fetch& f : r.fetches)
            addresses << f.url;
        for (const QString& url : addresses) {
            anyOnTheMirror = anyOnTheMirror || url.contains(host, Qt::CaseInsensitive);
            shown << r.labelFor(url) << RunnerSpec::forPeople(url);
        }
        for (const QString& text : shown)
            QVERIFY2(!text.contains(host, Qt::CaseInsensitive), qPrintable(r.id + QStringLiteral(": ") + text));
    }
    QVERIFY(anyOnTheMirror); // the catalog still fetches from it
}

// "source" says where people get a runner: its kind, the label shown after "From", and its page there
// when one is known. A kind this launcher does not know is shown as a website; an entry from before
// "source" is from its repository; a source that is not https or has no label leaves the entry out.
void TestRunnerCatalog::aSourceIsReadAndAnEntryWithoutOneIsFromItsRepository()
{
    const auto source = [](const QString& kind, const QString& label, const QString& url = {}) {
        QJsonObject o{{QStringLiteral("kind"), kind}, {QStringLiteral("label"), label}};
        if (!url.isEmpty())
            o.insert(QStringLiteral("url"), url);
        return o;
    };
    const QJsonObject shared = with(with(with(releaseRunner(QStringLiteral("shared")), QStringLiteral("repo"), QJsonValue::Undefined),
                                         QStringLiteral("assetUrl"), QStringLiteral("https://files.example.com/shared/{tag}/shared.zip")),
                                    QStringLiteral("source"), source(QStringLiteral("fluxer"), QStringLiteral("Fluxer")));
    const QJsonArray runners{
        with(releaseRunner(QStringLiteral("on-github")), QStringLiteral("source"),
             source(QStringLiteral("github"), QStringLiteral("GitHub"), QStringLiteral("https://github.com/owner/on-github/releases"))),
        shared,
        with(releaseRunner(QStringLiteral("on-discord")), QStringLiteral("source"),
             source(QStringLiteral("discord"), QStringLiteral("Discord"), QStringLiteral("https://discord.com/channels/1/2/3"))),
        with(releaseRunner(QStringLiteral("elsewhere")), QStringLiteral("source"),
             source(QStringLiteral("forum"), QStringLiteral("the Example forum"), QStringLiteral("https://forum.example.org/t/1"))),
        releaseRunner(QStringLiteral("older")),
        with(with(releaseRunner(QStringLiteral("older-forge")), QStringLiteral("forge"), QStringLiteral("https://git.gtahub.st")), QStringLiteral("repo"),
             QStringLiteral("owner/older-forge")),
        with(releaseRunner(QStringLiteral("http-source")), QStringLiteral("source"),
             source(QStringLiteral("website"), QStringLiteral("Example"), QStringLiteral("http://example.org/"))),
        with(releaseRunner(QStringLiteral("no-label")), QStringLiteral("source"), QJsonObject{{QStringLiteral("kind"), QStringLiteral("fluxer")}}),
    };
    const RunnerCatalog c = RunnerCatalog::parse(document(runners));
    QVERIFY2(c.usable(), qPrintable(c.error));
    QCOMPARE(c.runners.size(), 6);
    QCOMPARE(c.skipped.size(), 2);
    QVERIFY2(c.skipped.at(0).contains(QStringLiteral("source.url is not an https URL")), qPrintable(c.skipped.at(0)));
    QVERIFY2(c.skipped.at(1).contains(QStringLiteral("source names no label")), qPrintable(c.skipped.at(1)));
    using Kind = RunnerSpec::Source::Kind;

    const RunnerSpec& github = c.runners.at(0);
    QCOMPARE(github.source.kind, Kind::GitHub);
    QVERIFY(github.fromGitHub());
    QCOMPARE(github.fromLabel(), QStringLiteral("From GitHub"));
    QCOMPARE(github.source.url, QStringLiteral("https://github.com/owner/on-github/releases"));

    const RunnerSpec& fluxer = c.runners.at(1);
    QCOMPARE(fluxer.source.kind, Kind::Fluxer);
    QVERIFY(!fluxer.fromGitHub());
    QCOMPARE(fluxer.fromLabel(), QStringLiteral("From Fluxer"));
    QVERIFY(fluxer.source.url.isEmpty());

    const RunnerSpec& discord = c.runners.at(2);
    QCOMPARE(discord.source.kind, Kind::Discord);
    QVERIFY(!discord.fromGitHub());
    QCOMPARE(discord.fromLabel(), QStringLiteral("From Discord"));
    QCOMPARE(discord.source.url, QStringLiteral("https://discord.com/channels/1/2/3"));

    const RunnerSpec& elsewhere = c.runners.at(3);
    QCOMPARE(elsewhere.source.kind, Kind::Website);
    QCOMPARE(elsewhere.fromLabel(), QStringLiteral("From the Example forum"));

    const RunnerSpec& older = c.runners.at(4);
    QCOMPARE(older.source.kind, Kind::GitHub);
    QCOMPARE(older.source.url, QStringLiteral("https://github.com/owner/older"));
    const RunnerSpec& olderForge = c.runners.at(5);
    QCOMPARE(olderForge.source.kind, Kind::Website);
    QCOMPARE(olderForge.fromLabel(), QStringLiteral("From the community mirror"));
    QCOMPARE(olderForge.source.url, QStringLiteral("https://git.gtahub.st/owner/older-forge"));

    // with neither a source nor a repository there is nothing to name
    RunnerSpec bare;
    QCOMPARE(bare.source.kind, Kind::None);
    QVERIFY(bare.fromLabel().isEmpty());
}

// Every curated runner names where it comes from: GitHub exactly when its repository is on GitHub, and
// for a file XSEmu's download mirror keeps a copy of, where its author shared it, never the mirror.
void TestRunnerCatalog::eachBuiltInRunnerSaysWhereItComesFromAndNeverNamesTheDownloadMirror()
{
    const RunnerCatalog c = RunnerCatalog::parse(RunnerCatalog::builtIn());
    QVERIFY2(c.skipped.isEmpty(), qPrintable(c.skipped.join(QLatin1Char('\n'))));
    using Kind = RunnerSpec::Source::Kind;
    QHash<QString, const RunnerSpec*> byId;
    bool anyHosted = false;
    for (const RunnerSpec& r : c.runners) {
        byId.insert(r.id, &r);
        QVERIFY2(r.source.kind != Kind::None && !r.source.label.isEmpty(), qPrintable(r.id));
        QCOMPARE(r.fromGitHub(), !r.repo.isEmpty() && r.forge.isEmpty());
        if (r.fromGitHub())
            QVERIFY2(r.source.url.startsWith(r.repoUrl(), Qt::CaseInsensitive), qPrintable(r.id + QStringLiteral(": ") + r.source.url));
        const QString host = QUrl(QString(r.assetUrl).replace(QLatin1String("{tag}"), QStringLiteral("t"))).host();
        if (host.isEmpty() || host == QLatin1String("github.com"))
            continue;
        anyHosted = true;
        for (const QString& text : {r.source.label, r.source.url, r.fromLabel()})
            QVERIFY2(!text.contains(host, Qt::CaseInsensitive), qPrintable(r.id + QStringLiteral(": ") + text));
    }
    QVERIFY(anyHosted); // the catalog still downloads a runner from XSEmu's mirror
    QVERIFY(byId.contains(QStringLiteral("larp")) && byId.contains(QStringLiteral("larp-gimzzy")));
    QCOMPARE(byId.value(QStringLiteral("larp"))->source.kind, Kind::Fluxer);
    QVERIFY(byId.value(QStringLiteral("larp"))->source.url.startsWith(QLatin1String("https://fluxer.com/channels/")));
    QCOMPARE(byId.value(QStringLiteral("larp-gimzzy"))->source.kind, Kind::Fluxer);
    QVERIFY(byId.value(QStringLiteral("larp-gimzzy"))->source.url.startsWith(QLatin1String("https://fluxer.com/channels/")));
    QVERIFY(byId.contains(QStringLiteral("larp-community")));
    QCOMPARE(byId.value(QStringLiteral("larp-community"))->source.url, QStringLiteral("https://github.com/larpcity/larp"));
    QVERIFY(byId.contains(QStringLiteral("darner")));
    QCOMPARE(byId.value(QStringLiteral("darner"))->source.kind, Kind::Website);
}

// The catalog's "linux" block (docs/launcher-linux.md): larp (Community) is supported with its own Linux
// package, the other larp builds and the two from SandBar's line experimental, victory-lite not at all;
// forLinux puts the Linux pin in place and is what Linux uses.
void TestRunnerCatalog::theLinuxBlockIsReadAndForLinuxAppliesIt()
{
    const RunnerCatalog c = RunnerCatalog::parse(RunnerCatalog::builtIn());
    QVERIFY2(c.skipped.isEmpty(), qPrintable(c.skipped.join(QLatin1Char('\n'))));
    const auto byId = [&c](const char* id) {
        for (const RunnerSpec& r : c.runners)
            if (r.id == QLatin1String(id))
                return r;
        return RunnerSpec{};
    };
    using S = RunnerSpec::LinuxSupport;
    const RunnerSpec community = byId("larp-community");
    QCOMPARE(community.linuxBuild.support, S::Supported);
    QVERIFY(community.assetName.contains(QStringLiteral("windows")));
    QCOMPARE(community.linuxBuild.winetricks, QStringList{QStringLiteral("d3dcompiler_47")});
    QCOMPARE(community.linuxBuild.prefixFiles.size(), 1);
    QCOMPARE(community.linuxBuild.prefixFiles.first().to, QStringLiteral("windows/system32/d3dcompiler_47.dll"));
    QCOMPARE(community.setup.size(), 1);
    const RunnerSpec onLinux = community.forLinux();
    QCOMPARE(onLinux.releaseTag, community.linuxBuild.releaseTag);
    QCOMPARE(onLinux.assetName, community.linuxBuild.assetName);
    QVERIFY(onLinux.assetName.contains(QStringLiteral("-linux-")));
    QCOMPARE(onLinux.assetSha256, community.linuxBuild.assetSha256);
    QCOMPARE(onLinux.fileSha256, community.linuxBuild.fileSha256); // the Linux build's own larp.exe
    QVERIFY(onLinux.fileSha256 != community.fileSha256);
    QCOMPARE(onLinux.executable, community.executable);
    QVERIFY(onLinux.setup.isEmpty()); // the NVIDIA driver profile means nothing under Proton
    QVERIFY(onLinux.recommendedFor(RunnerSpec::Vendor::Nvidia) && onLinux.recommendedFor(RunnerSpec::Vendor::Amd));
    QVERIFY(onLinux.isPinned());
    QVERIFY(onLinux.disclaimer.startsWith(community.linuxBuild.note)); // what its players report, on its card too
    const RunnerSpec twice = onLinux.forLinux();
    QCOMPARE(twice.assetName, onLinux.assetName);
    QCOMPARE(twice.disclaimer, onLinux.disclaimer);

    for (const char* id : {"larp", "larp-amd", "larp-gimzzy", "sandbar", "darner"}) {
        const RunnerSpec r = byId(id);
        QCOMPARE(r.linuxBuild.support, S::Experimental);
        const RunnerSpec l = r.forLinux();
        QCOMPARE(l.assetName, r.assetName); // the Windows package, run through Proton
        QVERIFY2(l.disclaimer.startsWith(QStringLiteral("Experimental on Linux")), id);
        QCOMPARE(l.forLinux().disclaimer, l.disclaimer);
        QCOMPARE(l.recommendFor, RunnerSpec::Vendor::Any); // never recommended there
        QVERIFY(l.setup.isEmpty());
    }
    // larp (Community)'s AMD build is Windows only: on Linux its Linux package serves AMD cards
    const RunnerSpec communityAmd = byId("larp-community-amd");
    QCOMPARE(communityAmd.repo, community.repo);
    QVERIFY(communityAmd.assetName.contains(QStringLiteral("-amd-windows-amd-")));
    QCOMPARE(communityAmd.recommendFor, RunnerSpec::Vendor::Amd);
    QVERIFY(communityAmd.setup.isEmpty());
    QCOMPARE(communityAmd.linuxBuild.support, S::None);
    QCOMPARE(communityAmd.forLinux().recommendFor, RunnerSpec::Vendor::Any);
    const RunnerSpec lite = byId("victory-lite");
    QCOMPARE(lite.linuxBuild.support, S::None);
    QCOMPARE(lite.forLinux().recommendMaxVramBytes, quint64(0));
#ifdef Q_OS_WIN
    QVERIFY(lite.availableHere() && lite.notHereReason().isEmpty());
#else
    QVERIFY(!lite.availableHere() && !lite.isPinned());
    QVERIFY(lite.notHereReason().startsWith(QStringLiteral("Not available on Linux")));
#endif

    // an entry with half a Linux pin, or a recommendation for an experimental one, is left out
    QJsonObject half = releaseRunner(QStringLiteral("half"));
    half.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("supported")}, {QStringLiteral("releaseTag"), QStringLiteral("v1")}});
    QJsonObject eager = releaseRunner(QStringLiteral("eager"));
    eager.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("experimental")}, {QStringLiteral("note"), QStringLiteral("x")},
                                                      {QStringLiteral("recommendFor"), QJsonArray{QStringLiteral("amd")}}});
    QJsonObject quiet = releaseRunner(QStringLiteral("quiet"));
    quiet.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("none")}});
    QJsonObject verb = releaseRunner(QStringLiteral("verb"));
    verb.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("supported")},
                                                     {QStringLiteral("wine"), QJsonObject{{QStringLiteral("winetricks"), QJsonArray{QStringLiteral("a b")}}}}});
    // one that sets the runner's own prefix, or pins a Linux asset nothing can download, too
    QJsonObject prefix = releaseRunner(QStringLiteral("prefix"));
    prefix.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("supported")},
                                                       {QStringLiteral("wine"), QJsonObject{{QStringLiteral("amdEnvironment"), QJsonArray{QStringLiteral("WINEPREFIX=/tmp/p")}}}}});
    QJsonObject sourceless = releaseRunner(QStringLiteral("sourceless"));
    sourceless.remove(QStringLiteral("repo"));
    sourceless.insert(QStringLiteral("assetUrl"), QStringLiteral("https://example.invalid/{tag}/sourceless.zip"));
    sourceless.insert(QStringLiteral("linux"), QJsonObject{{QStringLiteral("support"), QStringLiteral("supported")}, {QStringLiteral("releaseTag"), QStringLiteral("v1")},
                                                           {QStringLiteral("assetName"), QStringLiteral("l.zip")}, {QStringLiteral("assetSha256"), QString(64, QLatin1Char('b'))}});
    const RunnerCatalog bad = RunnerCatalog::parse(document({half, eager, quiet, verb, prefix, sourceless, releaseRunner(QStringLiteral("fine"))}));
    QCOMPARE(bad.skippedIds, (QStringList{QStringLiteral("half"), QStringLiteral("eager"), QStringLiteral("quiet"), QStringLiteral("verb"), QStringLiteral("prefix"),
                                          QStringLiteral("sourceless")}));
    QCOMPARE(bad.runners.size(), 1);
}

void TestRunnerCatalog::setupStepsKeysAndRunnerArgumentsAreReadAndABrokenStepLeavesTheEntryOut()
{
    const auto command = [](const QJsonArray& args, const QJsonObject& codes) { return QJsonObject{{QStringLiteral("args"), args}, {QStringLiteral("exitCodes"), codes}}; };
    const QJsonObject step{{QStringLiteral("key"), QStringLiteral("driverSetting")},
                           {QStringLiteral("label"), QStringLiteral("Driver setting")},
                           {QStringLiteral("action"), QStringLiteral("Set driver setting")},
                           {QStringLiteral("undoAction"), QStringLiteral("Remove driver setting")},
                           {QStringLiteral("gpu"), QStringLiteral("nvidia")},
                           {QStringLiteral("program"), QStringLiteral("bin/setting.ps1")},
                           {QStringLiteral("check"), command({QStringLiteral("-Status")}, {{QStringLiteral("0"), QStringLiteral("done")}, {QStringLiteral("1"), QStringLiteral("notDone")}})},
                           {QStringLiteral("apply"), command({}, {{QStringLiteral("0"), QStringLiteral("done")}, {QStringLiteral("2"), QStringLiteral("needsAdmin")}, {QStringLiteral("3"), QStringLiteral("notApplicable")}})},
                           {QStringLiteral("undo"), command({QStringLiteral("-Remove")}, {{QStringLiteral("0"), QStringLiteral("done")}})},
                           {QStringLiteral("elevate"), QStringLiteral("always")},
                           {QStringLiteral("checkEveryPlay"), true},
                           {QStringLiteral("state"), QJsonArray{QStringLiteral("setting-backup.txt")}}};
    const QJsonObject setting{{QStringLiteral("key"), QStringLiteral("budget")},
                              {QStringLiteral("label"), QStringLiteral("Budget")},
                              {QStringLiteral("runnerArguments"), QJsonArray{QStringLiteral("--budget"), QStringLiteral("{value}")}},
                              {QStringLiteral("choices"), QJsonArray{QJsonObject{{QStringLiteral("label"), QStringLiteral("Default")}, {QStringLiteral("value"), QString()}},
                                                                     QJsonObject{{QStringLiteral("label"), QStringLiteral("4 GB")}, {QStringLiteral("value"), QStringLiteral("4096")}}}}};
    QJsonObject entry = with(releaseRunner(QStringLiteral("set-up")), QStringLiteral("setup"), QJsonArray{step});
    entry = with(entry, QStringLiteral("keys"), QJsonArray{QJsonObject{{QStringLiteral("keys"), QStringLiteral("F10")}, {QStringLiteral("action"), QStringLiteral("The settings menu")}}});
    entry = with(entry, QStringLiteral("settings"), QJsonArray{setting});
    const auto broken = [&step](const QString& id, const QString& key, const QJsonValue& value) {
        QJsonObject s = step;
        if (value.isUndefined())
            s.remove(key);
        else
            s.insert(key, value);
        return with(releaseRunner(id), QStringLiteral("setup"), QJsonArray{s});
    };
    const QList<QPair<QJsonObject, QString>> bad = {
        {broken(QStringLiteral("no-apply"), QStringLiteral("apply"), QJsonValue::Undefined), QStringLiteral("setup[].apply is missing")},
        {broken(QStringLiteral("odd-outcome"), QStringLiteral("apply"), command({}, {{QStringLiteral("0"), QStringLiteral("fine")}})), QStringLiteral("not an exit code and an outcome")},
        {broken(QStringLiteral("odd-code"), QStringLiteral("apply"), command({}, {{QStringLiteral("zero"), QStringLiteral("done")}})), QStringLiteral("not an exit code and an outcome")},
        {broken(QStringLiteral("no-codes"), QStringLiteral("apply"), QJsonObject{{QStringLiteral("args"), QJsonArray{}}}), QStringLiteral("setup[].apply.exitCodes is missing")},
        {broken(QStringLiteral("outside"), QStringLiteral("program"), QStringLiteral("../other.exe")), QStringLiteral("setup[].program is outside the install")},
        {broken(QStringLiteral("state-outside"), QStringLiteral("state"), QJsonArray{QStringLiteral("../backup.txt")}), QStringLiteral("setup[].state names ../backup.txt, which is outside the install")},
        {broken(QStringLiteral("undo-unnamed"), QStringLiteral("undoAction"), QJsonValue::Undefined), QStringLiteral("names undo and undoAction together, or neither")},
        {broken(QStringLiteral("new-elevate"), QStringLiteral("elevate"), QStringLiteral("sometimes")), QStringLiteral("setup[].elevate")},
        {broken(QStringLiteral("no-action"), QStringLiteral("action"), QJsonValue::Undefined), QStringLiteral("setup[].action is missing")},
        {with(releaseRunner(QStringLiteral("twice")), QStringLiteral("setup"), QJsonArray{step, step}), QStringLiteral("setup[].key is used by another step")},
        {with(releaseRunner(QStringLiteral("keyless")), QStringLiteral("keys"), QJsonArray{QJsonObject{{QStringLiteral("action"), QStringLiteral("x")}}}), QStringLiteral("keys[].keys is missing")},
    };
    QJsonArray runners{entry};
    for (const auto& [e, why] : bad)
        runners << e;
    const RunnerCatalog c = RunnerCatalog::parse(document(runners));
    QVERIFY2(c.usable(), qPrintable(c.error));
    QCOMPARE(c.runners.size(), 1);
    QCOMPARE(c.skipped.size(), bad.size());
    for (int i = 0; i < bad.size(); ++i)
        QVERIFY2(c.skipped.at(i).contains(bad.at(i).second), qPrintable(c.skipped.at(i)));

    using O = RunnerSpec::SetupStep::Outcome;
    const RunnerSpec& r = c.runners.first();
    QCOMPARE(r.setup.size(), 1);
    const RunnerSpec::SetupStep& st = r.setup.first();
    QCOMPARE(st.key, QStringLiteral("driverSetting"));
    QCOMPARE(st.gpu, RunnerSpec::Vendor::Nvidia);
    QCOMPARE(st.program, QStringLiteral("bin/setting.ps1"));
    QCOMPARE(st.elevate, RunnerSpec::SetupStep::Elevate::Always);
    QVERIFY(st.checkEveryPlay);
    QVERIFY(st.check && st.undo);
    QCOMPARE(st.check->args, QStringList{QStringLiteral("-Status")});
    QCOMPARE(st.check->outcome(1), O::NotDone);
    QCOMPARE(st.apply.outcome(2), O::NeedsAdmin);
    QCOMPARE(st.apply.outcome(3), O::NotApplicable);
    QCOMPARE(st.apply.outcome(7), O::Failed); // a code not listed
    QCOMPARE(st.undoAction, QStringLiteral("Remove driver setting"));
    QCOMPARE(st.state, QStringList{QStringLiteral("setting-backup.txt")});
    QCOMPARE(r.keys.size(), 1);
    QCOMPARE(r.keys.first().keys, QStringLiteral("F10"));
    QCOMPARE(r.settings.first().runnerArguments, (QStringList{QStringLiteral("--budget"), QStringLiteral("{value}")}));
    // the runner's own arguments go before the game's, whatever came first; at the end when there is no "--"
    RunnerSpec withTitle = r;
    withTitle.launchArgs = {QStringLiteral("run")};
    RunnerSpec::Option intro;
    intro.key = QStringLiteral("skipIntro");
    intro.on = true;
    intro.arguments = {QStringLiteral("--"), QStringLiteral("-skip")};
    withTitle.options = {intro};
    const QVariantMap chosen{{QStringLiteral("budget"), QStringLiteral("4096")}};
    QCOMPARE(withTitle.runArguments({}, {}, chosen),
             (QStringList{QStringLiteral("run"), QStringLiteral("--budget"), QStringLiteral("4096"), QStringLiteral("--"), QStringLiteral("-skip")}));
    QCOMPARE(withTitle.runArguments({}, {{QStringLiteral("skipIntro"), false}}, chosen), (QStringList{QStringLiteral("run"), QStringLiteral("--budget"), QStringLiteral("4096")}));
    QCOMPARE(withTitle.runArguments({}, {}, {}), (QStringList{QStringLiteral("run"), QStringLiteral("--"), QStringLiteral("-skip")}));

    // the curated larp family: larp checks with its own nvprofile before every Play and runs it as
    // administrator once it says so; GIMZZY's script checks with -Status and only works as administrator
    const RunnerCatalog built = RunnerCatalog::parse(RunnerCatalog::builtIn());
    const auto find = [&built](const QString& id) -> const RunnerSpec* {
        for (const RunnerSpec& s : built.runners) {
            if (s.id == id)
                return &s;
        }
        return nullptr;
    };
    const RunnerSpec* larp = find(QStringLiteral("larp"));
    const RunnerSpec* gimzzy = find(QStringLiteral("larp-gimzzy"));
    QVERIFY(larp && gimzzy);
    QCOMPARE(larp->setup.size(), 1);
    QCOMPARE(larp->setup.first().apply.args, QStringList{QStringLiteral("nvprofile")});
    QCOMPARE(larp->setup.first().elevate, RunnerSpec::SetupStep::Elevate::NeedsAdmin);
    QVERIFY(!larp->setup.first().check && !larp->setup.first().undo && larp->setup.first().checkEveryPlay);
    QCOMPARE(larp->setup.first().apply.outcome(2), O::NeedsAdmin);
    QCOMPARE(larp->setup.first().apply.outcome(3), O::NotApplicable);
    QCOMPARE(gimzzy->setup.size(), 1);
    QCOMPARE(gimzzy->setup.first().program, QStringLiteral("Gimzzy-Larp1/bin/nvidia-profile.ps1"));
    QCOMPARE(gimzzy->setup.first().elevate, RunnerSpec::SetupStep::Elevate::Always);
    QVERIFY(gimzzy->setup.first().check && gimzzy->setup.first().undo);
    QCOMPARE(gimzzy->setup.first().undo->args, QStringList{QStringLiteral("-Remove")});
    QCOMPARE(gimzzy->setup.first().state, QStringList{QStringLiteral("Gimzzy-Larp1/nvidia-profile-backup.txt")});
    // larp (Community)'s nv-profile always exits 0 alone, so it has no check: its apply runs as administrator
    // on the player's word, and its answer is kept
    const RunnerSpec* community = find(QStringLiteral("larp-community"));
    QVERIFY(community);
    QCOMPARE(community->setup.size(), 1);
    const RunnerSpec::SetupStep& heap = community->setup.first();
    QCOMPARE(heap.apply.args, (QStringList{QStringLiteral("nv-profile"), QStringLiteral("--mb"), QStringLiteral("2048")}));
    QCOMPARE(heap.elevate, RunnerSpec::SetupStep::Elevate::Always);
    QCOMPARE(heap.gpu, RunnerSpec::Vendor::Nvidia);
    QVERIFY(!heap.check && heap.undo && !heap.checkEveryPlay);
    QCOMPARE(heap.undo->args, (QStringList{QStringLiteral("nv-profile"), QStringLiteral("--remove")}));
    QCOMPARE(heap.apply.outcome(0), O::Done);
    QCOMPARE(heap.apply.outcome(1), O::Failed);
    QVERIFY(heap.program.isEmpty()); // its own Larp/bin/larp.exe
    for (const RunnerSpec* spec : {larp, gimzzy}) {
        QVERIFY(!spec->keys.isEmpty());
        const auto budget = std::find_if(spec->settings.cbegin(), spec->settings.cend(), [](const RunnerSpec::Setting& s) { return s.key == QLatin1String("cardBudget"); });
        QVERIFY(budget != spec->settings.cend());
        QCOMPARE(budget->runnerArguments, (QStringList{QStringLiteral("--card-budget"), QStringLiteral("{value}")}));
        QVERIFY(budget->arguments.isEmpty()); // an older launcher passes nothing for it
        // it reaches larp before the game's own arguments
        const QStringList args = spec->runArguments({{QStringLiteral("gameExe"), QStringLiteral("g.exe")}, {QStringLiteral("console"), QStringLiteral("series-s")}}, {},
                                                    {{QStringLiteral("cardBudget"), QStringLiteral("6144")}});
        QVERIFY2(args.indexOf(QStringLiteral("--card-budget")) >= 0 && args.indexOf(QStringLiteral("--card-budget")) < args.indexOf(QStringLiteral("--")), qPrintable(args.join(QLatin1Char(' '))));
        QCOMPARE(args.at(args.indexOf(QStringLiteral("--card-budget")) + 1), QStringLiteral("6144"));
        QCOMPARE(args.last(), QStringLiteral("-skipToIIS"));
    }
}

QTEST_GUILESS_MAIN(TestRunnerCatalog)
#include "tst_runnercatalog.moc"
