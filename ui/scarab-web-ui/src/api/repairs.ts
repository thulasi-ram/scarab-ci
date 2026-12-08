// Org settings › Repairs: an org's Diagnoses and their Repair.
import type { components } from "./schema";
import { api, errorText } from "./http";

export type Diagnosis = components["schemas"]["DiagnosisDto"];
export type DiagnosisFacts = components["schemas"]["DiagnosisFactsDto"];
export type DiagnosisList = components["schemas"]["DiagnosisListDto"];
export type DiagnosisDetail = components["schemas"]["DiagnosisDetailDto"];
export type RepairResult = components["schemas"]["RepairResultDto"];

/** `GET /v1/orgs/{org}/diagnoses`. */
export async function listDiagnoses(org: string): Promise<DiagnosisList> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/diagnoses", {
    params: { path: { org } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not list the Diagnoses (${response.status})`);
  }
  return data;
}

/** `GET /v1/orgs/{org}/diagnoses/{id}`: an open one comes with what the
 *  forge says now. */
export async function getDiagnosis(org: string, id: string): Promise<DiagnosisDetail> {
  const { data, error, response } = await api.GET("/v1/orgs/{org}/diagnoses/{id}", {
    params: { path: { org, id } },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `could not read the Diagnosis (${response.status})`);
  }
  return data;
}

/** `POST /v1/orgs/{org}/diagnoses/{id}/repair`, sending the facts the admin
 *  reviewed. Always asks for a passkey. */
export async function repairDiagnosis(
  org: string,
  id: string,
  expect: DiagnosisFacts,
): Promise<RepairResult> {
  const { data, error, response } = await api.POST("/v1/orgs/{org}/diagnoses/{id}/repair", {
    params: { path: { org, id } },
    body: { expect },
  });
  if (error || !data) {
    throw new Error(errorText(error) || `the Repair was not applied (${response.status})`);
  }
  return data;
}
