'use strict';
const fs = require('fs');
const app = require('express')();

const port = 9979;
const rdfServerUrl = process.env.BLAZEGRAPH_URL;
// OSM API used to validate OAuth 2.0 tokens, e.g. https://master.apis.dev.openstreetmap.org for testing
const osmApiUrl = process.env.OSM_API_URL || 'https://api.openstreetmap.org';

app.use(function (req, res, next) {
	res.header('Access-Control-Allow-Origin', '*');
	res.header('Access-Control-Allow-Methods', 'PUT,DELETE,OPTIONS');
	res.header('Access-Control-Allow-Headers', 'Content-Type, Authorization, Content-Length, X-Requested-With');
	next();
});

app.options("/*", function (req, res) {
	res.sendStatus(200);
});

app.use(validateOsmToken);

app.use(require('body-parser').urlencoded({extended: true}));
app.put('/store/v1/:taskId/:osmType/:osmId/:selection', handleRequest);
app.delete('/store/v1/:taskId/:osmType/:osmId', handleRequest);

app.listen(port, (err) => {
	if (err) {
		console.error(err);
	} else {
		console.log(`server is listening on ${port}`);
	}
});


class MyError extends Error {
	constructor(code, msg) {
		super();
		this.code = code;
		this.msg = msg;
	}
}

async function handleRequest(req, resp) {
	try {
		const isDelete = req.method === 'DELETE';
		if (!isDelete && req.method !== 'PUT') {
			throw new MyError(500, 'Unknown method');
		}

		const taskId = parseTaskId(req);
		const osmType = parseOsmType(req);
		const osmId = parseOsmId(req);
		const selection = isDelete ? false : parseSelection(req);
		const userName = req.osmUser.display_name;

		const logValues = [new Date().toISOString(), userName, taskId, `${osmType}/${osmId}`, req.method];
		if (selection) logValues.push(selection);
		const logStr = logValues.join('\t') + '\n';
		console.log(logStr);
		fs.appendFile('vote-log.txt', logStr, function (err) {
			if (err) console.error(err);
		});

		const sparql = isDelete
			? sparqlDeleteVote(taskId, osmType, osmId, userName)
			: sparqlPutVote(taskId, osmType, osmId, userName, selection);

		await postToServer(sparql);

		resp.status(201).send('OK');

	} catch (err) {
		if (err instanceof MyError) {
			resp.status(err.code).send(err.msg);
		} else {
			resp.status(500).send('boom');
		}
		try {
			if (err instanceof MyError) {
				console.error(err.msg, JSON.stringify(req.params), JSON.stringify(req.body));
			} else {
				console.error(err, JSON.stringify(req.params), JSON.stringify(req.body));
			}
		} catch (e2) {
			console.error(err);
		}
	}
}

function parseTaskId(req) {
	// May contain letters, numbers anywhere, and -:_ symbols anywhere except first and last position
	// Matches osmutils.py - reSimpleLocalName
	const taskId = req.params.taskId;
	if (!/^[0-9a-zA-Z_]([-:0-9a-zA-Z_]{0,30}[0-9a-zA-Z_])?$/.test(taskId)) {
		throw new MyError(400, 'bad taskId');
	}
	return taskId;
}

function parseOsmType(req) {
	const osmType = req.params.osmType;
	if (!['node', 'way', 'relation'].includes(osmType)) {
		throw new MyError(400, 'bad osmType');
	}
	return osmType;
}

function parseOsmId(req) {
	const osmId = req.params.osmId;
	if (!/^[0-9]{1,16}$/.test(osmId) || osmId === '0') {
		throw new MyError(400, 'bad osmId');
	}
	return osmId;
}

function parseSelection(req) {
	const selection = req.params.selection;
	if (!/^(yes|no|[a-z])$/.test(selection)) {
		throw new MyError(400, 'bad selection');
	}
	return selection;
}

/**
 * Validates the OSM OAuth 2.0 bearer token by asking the OSM API who it belongs to,
 * and stores that user as req.osmUser. The user name and ID sent by the client are ignored.
 */
async function validateOsmToken(req, res, next) {
	const match = /^Bearer\s+(\S+)$/i.exec(req.headers.authorization || '');
	if (!match) {
		return res.status(401).send('missing OAuth 2.0 bearer token');
	}
	let osmResponse;
	try {
		osmResponse = await fetch(`${osmApiUrl}/api/0.6/user/details.json`, {
			headers: {Authorization: `Bearer ${match[1]}`},
			signal: AbortSignal.timeout(15000)
		});
	} catch (err) {
		console.error('OSM token validation failed:', err);
		return res.status(502).send('unable to validate token with OSM');
	}
	if (osmResponse.status === 401 || osmResponse.status === 403) {
		return res.status(401).send('invalid OAuth token');
	}
	if (!osmResponse.ok) {
		console.error('OSM token validation returned', osmResponse.status);
		return res.status(502).send('unable to validate token with OSM');
	}
	const user = (await osmResponse.json()).user;
	if (!user || !user.id || !user.display_name) {
		return res.status(502).send('unexpected OSM user details response');
	}
	req.osmUser = user;
	next();
}

async function postToServer(sparql) {
	const rdfResponse = await fetch(rdfServerUrl, {
		method: 'POST',
		body: new URLSearchParams({update: sparql})
	});
	if (rdfResponse.status !== 200) {
		console.error('statusCode:', rdfResponse.status);
		throw new Error(await rdfResponse.text());
	}
}

function sparqlPutVote(taskId, osmType, osmId, userName, selection) {
	const prefixes = [
		'prefix osmnode: <https://www.openstreetmap.org/node/>',
		'prefix osmway: <https://www.openstreetmap.org/way/>',
		'prefix osmrel: <https://www.openstreetmap.org/relation/>',
		'prefix osmm: <https://www.openstreetmap.org/meta/>'
	];

	const userURI = `<https://www.openstreetmap.org/user/${encodeURIComponent(userName)}>`;
	const taskURI = `<https://www.openstreetmap.org/task/${taskId}/${osmType}/${osmId}>`;
	const sparqlOsmId = `osm${osmType === 'relation' ? 'rel' : osmType}:${osmId}`;

	const statements = [
		`${sparqlOsmId} osmm:task ${taskURI} .`,
		`${taskURI} osmm:taskId "${taskId}" .`,
		`${taskURI} ${userURI} osmm:pick_${selection} .`,
		`${taskURI} ${userURI} "${(new Date()).toISOString()}"^^xsd:dateTime .`
	];

	return `${prefixes.join('\n')}` +
		`INSERT { ${statements.join('\n')} } WHERE {};`;
}

function sparqlDeleteVote(taskId, osmType, osmId, userName) {
	const userURI = `<https://www.openstreetmap.org/user/${encodeURIComponent(userName)}>`;
	const taskURI = `<https://www.openstreetmap.org/task/${taskId}/${osmType}/${osmId}>`;

	return `DELETE { ${taskURI} ${userURI} ?o } WHERE { ${taskURI} ${userURI} ?o . };`
}
