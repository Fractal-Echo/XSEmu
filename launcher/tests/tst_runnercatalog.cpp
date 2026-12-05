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
    for (const QString& id : {QStringLiteral("kelvaroq"), QStringLiteral("darner"), QStringLiteral("victory-dexnom"), QStringLiteral("whiplash-amd")})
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
                                       with(releaseRunner(QStringLiteral("kelvaroq")), QStringLiteral("embed"), QStringLiteral("newmode"))});
    QVERIFY(RunnerCatalog::save(saved));
    c = RunnerCatalog::atStart(&state, &read);
    QCOMPARE(state.source, RunnerCatalog::Source::Cache);
    QVERIFY(state.at.isValid());
    QCOMPARE(read, saved);
    QCOMPARE(c.runners.size(), 2);
    QCOMPARE(c.runners.at(0).id, QStringLiteral("saved"));
    QCOMPARE(c.runners.at(1).id, QStringLiteral("kelvaroq"));
    const QList<RunnerSpec> builtInList = RunnerCatalog::parse(RunnerCatalog::builtIn()).runners;
    const auto builtInKelvaroq = std::find_if(builtInList.begin(), builtInList.end(), [](const RunnerSpec& r) { return r.id == QLatin1String("kelvaroq"); });
    QVERIFY(builtInKelvaroq != builtInList.end());
    QCOMPARE(c.runners.at(1).releaseTag, builtInKelvaroq->releaseTag);
    QCOMPARE(c.runners.at(1).assetSha256, builtInKelvaroq->assetSha256);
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
    const RunnerSpec* before = Runners::find(QStringLiteral("kelvaroq"));
    QVERIFY(before);
    const QString beforeName = before->name;

    AppSettings settings(m_dir.filePath(QStringLiteral("fetch.ini")));
    settings.setRunnerCatalogUrl(m_server.url().toString());
    RunnerManager manager;
    manager.setSettings(&settings);
    m_server.body = document({releaseRunner(QStringLiteral("kelvaroq"), QStringLiteral("v9.0.0")), releaseRunner(QStringLiteral("brand-new")),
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
    QCOMPARE(Runners::find(QStringLiteral("kelvaroq"))->releaseTag, QStringLiteral("v9.0.0"));
    QCOMPARE(Runners::catalogState().source, RunnerCatalog::Source::Fetched);
    QCOMPARE(Runners::catalogState().skipped.size(), 1);
    QVERIFY(Runners::catalogState().skipped.first().startsWith(QStringLiteral("bad: ")));
    // every runner of the old list and the new one is shown again, the gone ones as gone
    QStringList ids;
    for (const QList<QVariant>& args : changed)
        ids << args.first().toString();
    QVERIFY(ids.contains(QStringLiteral("brand-new")));
    QVERIFY(ids.contains(QStringLiteral("darner")));
    QVERIFY(ids.contains(QStringLiteral("kelvaroq")));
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
    // Whiplash has no repository to ask, so a moved pin was its only update, and a pin compiled into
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

QTEST_GUILESS_MAIN(TestRunnerCatalog)
#include "tst_runnercatalog.moc"
