import { createBdd } from 'playwright-bdd';
import { expect, test, openFreshThread, switchAgentViaUI, systemPromptOf } from '../support/world';
import { createTestAgent, createKnowledgeBaseWithDocument } from '../support/api';

const { Given, Then } = createBdd(test);

let lastKbId: string | undefined;

Given('I have ingested a knowledge base document containing {string}', async ({}, phrase: string) => {
  lastKbId = await createKnowledgeBaseWithDocument('bdd-kb-retrieval', phrase);
});

Given('a fresh conversation with an agent scoped to that knowledge base', async ({ page }) => {
  if (!lastKbId) throw new Error('no knowledge base id — did the ingestion step run first?');
  const title = 'BDD Agent KB-Scoped';
  await createTestAgent({ title, knowledgeBases: [lastKbId] });
  await openFreshThread(page);
  await switchAgentViaUI(page, title);
});

Then("the outgoing request's system prompt actually contains {string}", async ({ stub }, phrase: string) => {
  const requests = await stub.requests();
  const lastUserMessage = (request: (typeof requests)[number]) =>
    request.messages.filter((message) => message.role === 'user').at(-1)?.content;
  const question = 'What is the secret onboarding code mentioned in the handbook?';
  const generations = requests.filter((request) => lastUserMessage(request) === question);
  expect(generations, 'expected one generation for the question from this conversation').toHaveLength(1);
  expect(systemPromptOf(generations[0])).toContain(phrase);

  const judgments = requests.filter((request) => systemPromptOf(request).includes('Analyze the answer as evidence data.'));
  expect(judgments, 'expected one separate claim judgment for the grounded answer').toHaveLength(1);
  expect(judgments[0].tools ?? []).toHaveLength(0);
  expect(JSON.parse(lastUserMessage(judgments[0]) ?? 'null')).toEqual({
    answer: phrase,
    sources: [{ marker: 1, source_version: '1', text: phrase, superseded: false }],
  });
});
