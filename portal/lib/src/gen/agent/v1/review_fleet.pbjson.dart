// This is a generated file - do not edit.
//
// Generated from agent/v1/review_fleet.proto.

// @dart = 3.3

// ignore_for_file: annotate_overrides, camel_case_types, comment_references
// ignore_for_file: constant_identifier_names
// ignore_for_file: curly_braces_in_flow_control_structures
// ignore_for_file: deprecated_member_use_from_same_package, library_prefixes
// ignore_for_file: non_constant_identifier_names, prefer_relative_imports
// ignore_for_file: unused_import

import 'dart:convert' as $convert;
import 'dart:core' as $core;
import 'dart:typed_data' as $typed_data;

@$core.Deprecated('Use fleetSessionDescriptor instead')
const FleetSession$json = {
  '1': 'FleetSession',
  '2': [
    {'1': 'id', '3': 1, '4': 1, '5': 9, '10': 'id'},
    {'1': 'user', '3': 2, '4': 1, '5': 9, '10': 'user'},
    {'1': 'repo', '3': 3, '4': 1, '5': 9, '10': 'repo'},
    {'1': 'backend', '3': 4, '4': 1, '5': 9, '10': 'backend'},
    {'1': 'base_url', '3': 5, '4': 1, '5': 9, '10': 'baseUrl'},
    {'1': 'token_ref', '3': 6, '4': 1, '5': 9, '10': 'tokenRef'},
    {'1': 'skill', '3': 7, '4': 1, '5': 9, '10': 'skill'},
    {
      '1': 'slack_trigger_channel',
      '3': 8,
      '4': 1,
      '5': 9,
      '10': 'slackTriggerChannel'
    },
    {
      '1': 'slack_progress_channel',
      '3': 9,
      '4': 1,
      '5': 9,
      '10': 'slackProgressChannel'
    },
    {'1': 'poll_secs', '3': 10, '4': 1, '5': 4, '10': 'pollSecs'},
    {'1': 'enabled', '3': 11, '4': 1, '5': 8, '10': 'enabled'},
    {'1': 'created_at', '3': 12, '4': 1, '5': 3, '10': 'createdAt'},
    {'1': 'updated_at', '3': 13, '4': 1, '5': 3, '10': 'updatedAt'},
    {'1': 'forge_id', '3': 14, '4': 1, '5': 9, '10': 'forgeId'},
    {'1': 'transport_id', '3': 15, '4': 1, '5': 9, '10': 'transportId'},
    {
      '1': 'index',
      '3': 16,
      '4': 1,
      '5': 11,
      '6': '.agent.v1.FleetIndexStatus',
      '10': 'index'
    },
    {'1': 'pr_authors', '3': 17, '4': 3, '5': 9, '10': 'prAuthors'},
    {'1': 'max_prs', '3': 18, '4': 1, '5': 13, '10': 'maxPrs'},
    {'1': 'post', '3': 19, '4': 1, '5': 9, '10': 'post'},
  ],
};

/// Descriptor for `FleetSession`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetSessionDescriptor = $convert.base64Decode(
    'CgxGbGVldFNlc3Npb24SDgoCaWQYASABKAlSAmlkEhIKBHVzZXIYAiABKAlSBHVzZXISEgoEcm'
    'VwbxgDIAEoCVIEcmVwbxIYCgdiYWNrZW5kGAQgASgJUgdiYWNrZW5kEhkKCGJhc2VfdXJsGAUg'
    'ASgJUgdiYXNlVXJsEhsKCXRva2VuX3JlZhgGIAEoCVIIdG9rZW5SZWYSFAoFc2tpbGwYByABKA'
    'lSBXNraWxsEjIKFXNsYWNrX3RyaWdnZXJfY2hhbm5lbBgIIAEoCVITc2xhY2tUcmlnZ2VyQ2hh'
    'bm5lbBI0ChZzbGFja19wcm9ncmVzc19jaGFubmVsGAkgASgJUhRzbGFja1Byb2dyZXNzQ2hhbm'
    '5lbBIbCglwb2xsX3NlY3MYCiABKARSCHBvbGxTZWNzEhgKB2VuYWJsZWQYCyABKAhSB2VuYWJs'
    'ZWQSHQoKY3JlYXRlZF9hdBgMIAEoA1IJY3JlYXRlZEF0Eh0KCnVwZGF0ZWRfYXQYDSABKANSCX'
    'VwZGF0ZWRBdBIZCghmb3JnZV9pZBgOIAEoCVIHZm9yZ2VJZBIhCgx0cmFuc3BvcnRfaWQYDyAB'
    'KAlSC3RyYW5zcG9ydElkEjAKBWluZGV4GBAgASgLMhouYWdlbnQudjEuRmxlZXRJbmRleFN0YX'
    'R1c1IFaW5kZXgSHQoKcHJfYXV0aG9ycxgRIAMoCVIJcHJBdXRob3JzEhcKB21heF9wcnMYEiAB'
    'KA1SBm1heFBycxISCgRwb3N0GBMgASgJUgRwb3N0');

@$core.Deprecated('Use fleetIndexStatusDescriptor instead')
const FleetIndexStatus$json = {
  '1': 'FleetIndexStatus',
  '2': [
    {'1': 'state', '3': 1, '4': 1, '5': 9, '10': 'state'},
    {'1': 'base_sha', '3': 2, '4': 1, '5': 9, '10': 'baseSha'},
    {'1': 'files', '3': 3, '4': 1, '5': 4, '10': 'files'},
    {'1': 'bytes', '3': 4, '4': 1, '5': 4, '10': 'bytes'},
    {'1': 'partial', '3': 5, '4': 1, '5': 8, '10': 'partial'},
    {'1': 'error', '3': 6, '4': 1, '5': 9, '10': 'error'},
    {'1': 'built_at', '3': 7, '4': 1, '5': 3, '10': 'builtAt'},
    {'1': 'updated_at', '3': 8, '4': 1, '5': 3, '10': 'updatedAt'},
  ],
};

/// Descriptor for `FleetIndexStatus`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetIndexStatusDescriptor = $convert.base64Decode(
    'ChBGbGVldEluZGV4U3RhdHVzEhQKBXN0YXRlGAEgASgJUgVzdGF0ZRIZCghiYXNlX3NoYRgCIA'
    'EoCVIHYmFzZVNoYRIUCgVmaWxlcxgDIAEoBFIFZmlsZXMSFAoFYnl0ZXMYBCABKARSBWJ5dGVz'
    'EhgKB3BhcnRpYWwYBSABKAhSB3BhcnRpYWwSFAoFZXJyb3IYBiABKAlSBWVycm9yEhkKCGJ1aW'
    'x0X2F0GAcgASgDUgdidWlsdEF0Eh0KCnVwZGF0ZWRfYXQYCCABKANSCXVwZGF0ZWRBdA==');

@$core.Deprecated('Use fleetListRequestDescriptor instead')
const FleetListRequest$json = {
  '1': 'FleetListRequest',
};

/// Descriptor for `FleetListRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetListRequestDescriptor =
    $convert.base64Decode('ChBGbGVldExpc3RSZXF1ZXN0');

@$core.Deprecated('Use fleetSessionListDescriptor instead')
const FleetSessionList$json = {
  '1': 'FleetSessionList',
  '2': [
    {
      '1': 'sessions',
      '3': 1,
      '4': 3,
      '5': 11,
      '6': '.agent.v1.FleetSession',
      '10': 'sessions'
    },
  ],
};

/// Descriptor for `FleetSessionList`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetSessionListDescriptor = $convert.base64Decode(
    'ChBGbGVldFNlc3Npb25MaXN0EjIKCHNlc3Npb25zGAEgAygLMhYuYWdlbnQudjEuRmxlZXRTZX'
    'NzaW9uUghzZXNzaW9ucw==');

@$core.Deprecated('Use fleetSessionRefDescriptor instead')
const FleetSessionRef$json = {
  '1': 'FleetSessionRef',
  '2': [
    {'1': 'id', '3': 1, '4': 1, '5': 9, '10': 'id'},
  ],
};

/// Descriptor for `FleetSessionRef`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetSessionRefDescriptor =
    $convert.base64Decode('Cg9GbGVldFNlc3Npb25SZWYSDgoCaWQYASABKAlSAmlk');

@$core.Deprecated('Use fleetDeleteReplyDescriptor instead')
const FleetDeleteReply$json = {
  '1': 'FleetDeleteReply',
  '2': [
    {'1': 'deleted', '3': 1, '4': 1, '5': 8, '10': 'deleted'},
  ],
};

/// Descriptor for `FleetDeleteReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetDeleteReplyDescriptor = $convert.base64Decode(
    'ChBGbGVldERlbGV0ZVJlcGx5EhgKB2RlbGV0ZWQYASABKAhSB2RlbGV0ZWQ=');

@$core.Deprecated('Use fleetReindexRequestDescriptor instead')
const FleetReindexRequest$json = {
  '1': 'FleetReindexRequest',
  '2': [
    {'1': 'id', '3': 1, '4': 1, '5': 9, '10': 'id'},
  ],
};

/// Descriptor for `FleetReindexRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetReindexRequestDescriptor = $convert
    .base64Decode('ChNGbGVldFJlaW5kZXhSZXF1ZXN0Eg4KAmlkGAEgASgJUgJpZA==');

@$core.Deprecated('Use fleetReindexReplyDescriptor instead')
const FleetReindexReply$json = {
  '1': 'FleetReindexReply',
  '2': [
    {'1': 'outcome', '3': 1, '4': 1, '5': 9, '10': 'outcome'},
    {'1': 'retry_after_secs', '3': 2, '4': 1, '5': 13, '10': 'retryAfterSecs'},
  ],
};

/// Descriptor for `FleetReindexReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetReindexReplyDescriptor = $convert.base64Decode(
    'ChFGbGVldFJlaW5kZXhSZXBseRIYCgdvdXRjb21lGAEgASgJUgdvdXRjb21lEigKEHJldHJ5X2'
    'FmdGVyX3NlY3MYAiABKA1SDnJldHJ5QWZ0ZXJTZWNz');

@$core.Deprecated('Use fleetSetEnabledRequestDescriptor instead')
const FleetSetEnabledRequest$json = {
  '1': 'FleetSetEnabledRequest',
  '2': [
    {'1': 'id', '3': 1, '4': 1, '5': 9, '10': 'id'},
    {'1': 'enabled', '3': 2, '4': 1, '5': 8, '10': 'enabled'},
  ],
};

/// Descriptor for `FleetSetEnabledRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List fleetSetEnabledRequestDescriptor =
    $convert.base64Decode(
        'ChZGbGVldFNldEVuYWJsZWRSZXF1ZXN0Eg4KAmlkGAEgASgJUgJpZBIYCgdlbmFibGVkGAIgAS'
        'gIUgdlbmFibGVk');

@$core.Deprecated('Use reviewNowRequestDescriptor instead')
const ReviewNowRequest$json = {
  '1': 'ReviewNowRequest',
  '2': [
    {'1': 'session_id', '3': 1, '4': 1, '5': 9, '10': 'sessionId'},
    {'1': 'pr_number', '3': 2, '4': 1, '5': 4, '10': 'prNumber'},
    {'1': 'force', '3': 3, '4': 1, '5': 8, '10': 'force'},
  ],
};

/// Descriptor for `ReviewNowRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List reviewNowRequestDescriptor = $convert.base64Decode(
    'ChBSZXZpZXdOb3dSZXF1ZXN0Eh0KCnNlc3Npb25faWQYASABKAlSCXNlc3Npb25JZBIbCglwcl'
    '9udW1iZXIYAiABKARSCHByTnVtYmVyEhQKBWZvcmNlGAMgASgIUgVmb3JjZQ==');

@$core.Deprecated('Use reviewNowReplyDescriptor instead')
const ReviewNowReply$json = {
  '1': 'ReviewNowReply',
  '2': [
    {'1': 'accepted', '3': 1, '4': 1, '5': 8, '10': 'accepted'},
  ],
};

/// Descriptor for `ReviewNowReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List reviewNowReplyDescriptor = $convert.base64Decode(
    'Cg5SZXZpZXdOb3dSZXBseRIaCghhY2NlcHRlZBgBIAEoCFIIYWNjZXB0ZWQ=');

@$core.Deprecated('Use approveRequestDescriptor instead')
const ApproveRequest$json = {
  '1': 'ApproveRequest',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
    {'1': 'post', '3': 2, '4': 1, '5': 9, '10': 'post'},
  ],
};

/// Descriptor for `ApproveRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List approveRequestDescriptor = $convert.base64Decode(
    'Cg5BcHByb3ZlUmVxdWVzdBIbCglyZXZpZXdfaWQYASABKAlSCHJldmlld0lkEhIKBHBvc3QYAi'
    'ABKAlSBHBvc3Q=');

@$core.Deprecated('Use approveReplyDescriptor instead')
const ApproveReply$json = {
  '1': 'ApproveReply',
  '2': [
    {'1': 'status', '3': 1, '4': 1, '5': 9, '10': 'status'},
    {'1': 'detail', '3': 2, '4': 1, '5': 9, '10': 'detail'},
  ],
};

/// Descriptor for `ApproveReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List approveReplyDescriptor = $convert.base64Decode(
    'CgxBcHByb3ZlUmVwbHkSFgoGc3RhdHVzGAEgASgJUgZzdGF0dXMSFgoGZGV0YWlsGAIgASgJUg'
    'ZkZXRhaWw=');

@$core.Deprecated('Use reviewSummaryDescriptor instead')
const ReviewSummary$json = {
  '1': 'ReviewSummary',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
    {'1': 'repo', '3': 2, '4': 1, '5': 9, '10': 'repo'},
    {'1': 'pr_number', '3': 3, '4': 1, '5': 4, '10': 'prNumber'},
    {'1': 'head_sha', '3': 4, '4': 1, '5': 9, '10': 'headSha'},
    {'1': 'risk_score', '3': 5, '4': 1, '5': 1, '10': 'riskScore'},
    {'1': 'gate_failed', '3': 6, '4': 1, '5': 8, '10': 'gateFailed'},
    {'1': 'n_findings', '3': 7, '4': 1, '5': 13, '10': 'nFindings'},
    {'1': 'files_changed', '3': 8, '4': 1, '5': 13, '10': 'filesChanged'},
    {'1': 'additions', '3': 9, '4': 1, '5': 13, '10': 'additions'},
    {'1': 'deletions', '3': 10, '4': 1, '5': 13, '10': 'deletions'},
    {'1': 'status', '3': 11, '4': 1, '5': 9, '10': 'status'},
    {'1': 'requested_by', '3': 12, '4': 3, '5': 9, '10': 'requestedBy'},
    {'1': 'approved_by', '3': 13, '4': 1, '5': 9, '10': 'approvedBy'},
    {'1': 'pr_created_at_ms', '3': 14, '4': 1, '5': 4, '10': 'prCreatedAtMs'},
    {'1': 'reviewed_at_ms', '3': 15, '4': 1, '5': 4, '10': 'reviewedAtMs'},
    {'1': 'one_line', '3': 16, '4': 1, '5': 9, '10': 'oneLine'},
    {'1': 'has_condensed', '3': 17, '4': 1, '5': 8, '10': 'hasCondensed'},
  ],
};

/// Descriptor for `ReviewSummary`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List reviewSummaryDescriptor = $convert.base64Decode(
    'Cg1SZXZpZXdTdW1tYXJ5EhsKCXJldmlld19pZBgBIAEoCVIIcmV2aWV3SWQSEgoEcmVwbxgCIA'
    'EoCVIEcmVwbxIbCglwcl9udW1iZXIYAyABKARSCHByTnVtYmVyEhkKCGhlYWRfc2hhGAQgASgJ'
    'UgdoZWFkU2hhEh0KCnJpc2tfc2NvcmUYBSABKAFSCXJpc2tTY29yZRIfCgtnYXRlX2ZhaWxlZB'
    'gGIAEoCFIKZ2F0ZUZhaWxlZBIdCgpuX2ZpbmRpbmdzGAcgASgNUgluRmluZGluZ3MSIwoNZmls'
    'ZXNfY2hhbmdlZBgIIAEoDVIMZmlsZXNDaGFuZ2VkEhwKCWFkZGl0aW9ucxgJIAEoDVIJYWRkaX'
    'Rpb25zEhwKCWRlbGV0aW9ucxgKIAEoDVIJZGVsZXRpb25zEhYKBnN0YXR1cxgLIAEoCVIGc3Rh'
    'dHVzEiEKDHJlcXVlc3RlZF9ieRgMIAMoCVILcmVxdWVzdGVkQnkSHwoLYXBwcm92ZWRfYnkYDS'
    'ABKAlSCmFwcHJvdmVkQnkSJwoQcHJfY3JlYXRlZF9hdF9tcxgOIAEoBFINcHJDcmVhdGVkQXRN'
    'cxIkCg5yZXZpZXdlZF9hdF9tcxgPIAEoBFIMcmV2aWV3ZWRBdE1zEhkKCG9uZV9saW5lGBAgAS'
    'gJUgdvbmVMaW5lEiMKDWhhc19jb25kZW5zZWQYESABKAhSDGhhc0NvbmRlbnNlZA==');

@$core.Deprecated('Use listReviewsRequestDescriptor instead')
const ListReviewsRequest$json = {
  '1': 'ListReviewsRequest',
  '2': [
    {'1': 'repo', '3': 1, '4': 1, '5': 9, '10': 'repo'},
    {'1': 'session_id', '3': 2, '4': 1, '5': 9, '10': 'sessionId'},
    {'1': 'status', '3': 3, '4': 1, '5': 9, '10': 'status'},
    {'1': 'limit', '3': 4, '4': 1, '5': 13, '10': 'limit'},
    {'1': 'exclude_status', '3': 5, '4': 3, '5': 9, '10': 'excludeStatus'},
  ],
};

/// Descriptor for `ListReviewsRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List listReviewsRequestDescriptor = $convert.base64Decode(
    'ChJMaXN0UmV2aWV3c1JlcXVlc3QSEgoEcmVwbxgBIAEoCVIEcmVwbxIdCgpzZXNzaW9uX2lkGA'
    'IgASgJUglzZXNzaW9uSWQSFgoGc3RhdHVzGAMgASgJUgZzdGF0dXMSFAoFbGltaXQYBCABKA1S'
    'BWxpbWl0EiUKDmV4Y2x1ZGVfc3RhdHVzGAUgAygJUg1leGNsdWRlU3RhdHVz');

@$core.Deprecated('Use listReviewsReplyDescriptor instead')
const ListReviewsReply$json = {
  '1': 'ListReviewsReply',
  '2': [
    {
      '1': 'reviews',
      '3': 1,
      '4': 3,
      '5': 11,
      '6': '.agent.v1.ReviewSummary',
      '10': 'reviews'
    },
  ],
};

/// Descriptor for `ListReviewsReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List listReviewsReplyDescriptor = $convert.base64Decode(
    'ChBMaXN0UmV2aWV3c1JlcGx5EjEKB3Jldmlld3MYASADKAsyFy5hZ2VudC52MS5SZXZpZXdTdW'
    '1tYXJ5UgdyZXZpZXdz');

@$core.Deprecated('Use getReviewRequestDescriptor instead')
const GetReviewRequest$json = {
  '1': 'GetReviewRequest',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
  ],
};

/// Descriptor for `GetReviewRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List getReviewRequestDescriptor = $convert.base64Decode(
    'ChBHZXRSZXZpZXdSZXF1ZXN0EhsKCXJldmlld19pZBgBIAEoCVIIcmV2aWV3SWQ=');

@$core.Deprecated('Use getReviewReplyDescriptor instead')
const GetReviewReply$json = {
  '1': 'GetReviewReply',
  '2': [
    {
      '1': 'meta',
      '3': 1,
      '4': 1,
      '5': 11,
      '6': '.agent.v1.ReviewSummary',
      '10': 'meta'
    },
    {'1': 'body', '3': 2, '4': 1, '5': 9, '10': 'body'},
    {'1': 'truncated', '3': 3, '4': 1, '5': 8, '10': 'truncated'},
    {'1': 'condensed_body', '3': 4, '4': 1, '5': 9, '10': 'condensedBody'},
    {'1': 'condensed_stale', '3': 5, '4': 1, '5': 8, '10': 'condensedStale'},
    {'1': 'body_sha256', '3': 6, '4': 1, '5': 9, '10': 'bodySha256'},
  ],
};

/// Descriptor for `GetReviewReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List getReviewReplyDescriptor = $convert.base64Decode(
    'Cg5HZXRSZXZpZXdSZXBseRIrCgRtZXRhGAEgASgLMhcuYWdlbnQudjEuUmV2aWV3U3VtbWFyeV'
    'IEbWV0YRISCgRib2R5GAIgASgJUgRib2R5EhwKCXRydW5jYXRlZBgDIAEoCFIJdHJ1bmNhdGVk'
    'EiUKDmNvbmRlbnNlZF9ib2R5GAQgASgJUg1jb25kZW5zZWRCb2R5EicKD2NvbmRlbnNlZF9zdG'
    'FsZRgFIAEoCFIOY29uZGVuc2VkU3RhbGUSHwoLYm9keV9zaGEyNTYYBiABKAlSCmJvZHlTaGEy'
    'NTY=');

@$core.Deprecated('Use updateReviewRequestDescriptor instead')
const UpdateReviewRequest$json = {
  '1': 'UpdateReviewRequest',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
    {'1': 'body', '3': 2, '4': 1, '5': 9, '10': 'body'},
    {
      '1': 'condensed_body',
      '3': 3,
      '4': 1,
      '5': 9,
      '9': 0,
      '10': 'condensedBody',
      '17': true
    },
    {
      '1': 'expected_body_sha256',
      '3': 4,
      '4': 1,
      '5': 9,
      '10': 'expectedBodySha256'
    },
    {
      '1': 'one_line',
      '3': 5,
      '4': 1,
      '5': 9,
      '9': 1,
      '10': 'oneLine',
      '17': true
    },
  ],
  '8': [
    {'1': '_condensed_body'},
    {'1': '_one_line'},
  ],
};

/// Descriptor for `UpdateReviewRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List updateReviewRequestDescriptor = $convert.base64Decode(
    'ChNVcGRhdGVSZXZpZXdSZXF1ZXN0EhsKCXJldmlld19pZBgBIAEoCVIIcmV2aWV3SWQSEgoEYm'
    '9keRgCIAEoCVIEYm9keRIqCg5jb25kZW5zZWRfYm9keRgDIAEoCUgAUg1jb25kZW5zZWRCb2R5'
    'iAEBEjAKFGV4cGVjdGVkX2JvZHlfc2hhMjU2GAQgASgJUhJleHBlY3RlZEJvZHlTaGEyNTYSHg'
    'oIb25lX2xpbmUYBSABKAlIAVIHb25lTGluZYgBAUIRCg9fY29uZGVuc2VkX2JvZHlCCwoJX29u'
    'ZV9saW5l');

@$core.Deprecated('Use updateReviewReplyDescriptor instead')
const UpdateReviewReply$json = {
  '1': 'UpdateReviewReply',
  '2': [
    {'1': 'status', '3': 1, '4': 1, '5': 9, '10': 'status'},
    {'1': 'condensed_stale', '3': 2, '4': 1, '5': 8, '10': 'condensedStale'},
  ],
};

/// Descriptor for `UpdateReviewReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List updateReviewReplyDescriptor = $convert.base64Decode(
    'ChFVcGRhdGVSZXZpZXdSZXBseRIWCgZzdGF0dXMYASABKAlSBnN0YXR1cxInCg9jb25kZW5zZW'
    'Rfc3RhbGUYAiABKAhSDmNvbmRlbnNlZFN0YWxl');

@$core.Deprecated('Use skipReviewRequestDescriptor instead')
const SkipReviewRequest$json = {
  '1': 'SkipReviewRequest',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
  ],
};

/// Descriptor for `SkipReviewRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List skipReviewRequestDescriptor = $convert.base64Decode(
    'ChFTa2lwUmV2aWV3UmVxdWVzdBIbCglyZXZpZXdfaWQYASABKAlSCHJldmlld0lk');

@$core.Deprecated('Use skipReviewReplyDescriptor instead')
const SkipReviewReply$json = {
  '1': 'SkipReviewReply',
  '2': [
    {'1': 'status', '3': 1, '4': 1, '5': 9, '10': 'status'},
  ],
};

/// Descriptor for `SkipReviewReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List skipReviewReplyDescriptor = $convert
    .base64Decode('Cg9Ta2lwUmV2aWV3UmVwbHkSFgoGc3RhdHVzGAEgASgJUgZzdGF0dXM=');

@$core.Deprecated('Use skipReviewsRequestDescriptor instead')
const SkipReviewsRequest$json = {
  '1': 'SkipReviewsRequest',
  '2': [
    {'1': 'review_ids', '3': 1, '4': 3, '5': 9, '10': 'reviewIds'},
  ],
};

/// Descriptor for `SkipReviewsRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List skipReviewsRequestDescriptor =
    $convert.base64Decode(
        'ChJTa2lwUmV2aWV3c1JlcXVlc3QSHQoKcmV2aWV3X2lkcxgBIAMoCVIJcmV2aWV3SWRz');

@$core.Deprecated('Use skipResultDescriptor instead')
const SkipResult$json = {
  '1': 'SkipResult',
  '2': [
    {'1': 'review_id', '3': 1, '4': 1, '5': 9, '10': 'reviewId'},
    {'1': 'status', '3': 2, '4': 1, '5': 9, '10': 'status'},
  ],
};

/// Descriptor for `SkipResult`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List skipResultDescriptor = $convert.base64Decode(
    'CgpTa2lwUmVzdWx0EhsKCXJldmlld19pZBgBIAEoCVIIcmV2aWV3SWQSFgoGc3RhdHVzGAIgAS'
    'gJUgZzdGF0dXM=');

@$core.Deprecated('Use skipReviewsReplyDescriptor instead')
const SkipReviewsReply$json = {
  '1': 'SkipReviewsReply',
  '2': [
    {
      '1': 'results',
      '3': 1,
      '4': 3,
      '5': 11,
      '6': '.agent.v1.SkipResult',
      '10': 'results'
    },
  ],
};

/// Descriptor for `SkipReviewsReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List skipReviewsReplyDescriptor = $convert.base64Decode(
    'ChBTa2lwUmV2aWV3c1JlcGx5Ei4KB3Jlc3VsdHMYASADKAsyFC5hZ2VudC52MS5Ta2lwUmVzdW'
    'x0UgdyZXN1bHRz');

@$core.Deprecated('Use preflightRequestDescriptor instead')
const PreflightRequest$json = {
  '1': 'PreflightRequest',
};

/// Descriptor for `PreflightRequest`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List preflightRequestDescriptor =
    $convert.base64Decode('ChBQcmVmbGlnaHRSZXF1ZXN0');

@$core.Deprecated('Use preflightProbeDescriptor instead')
const PreflightProbe$json = {
  '1': 'PreflightProbe',
  '2': [
    {'1': 'name', '3': 1, '4': 1, '5': 9, '10': 'name'},
    {'1': 'status', '3': 2, '4': 1, '5': 9, '10': 'status'},
    {'1': 'detail', '3': 3, '4': 1, '5': 9, '10': 'detail'},
    {'1': 'latency_ms', '3': 4, '4': 1, '5': 13, '10': 'latencyMs'},
  ],
};

/// Descriptor for `PreflightProbe`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List preflightProbeDescriptor = $convert.base64Decode(
    'Cg5QcmVmbGlnaHRQcm9iZRISCgRuYW1lGAEgASgJUgRuYW1lEhYKBnN0YXR1cxgCIAEoCVIGc3'
    'RhdHVzEhYKBmRldGFpbBgDIAEoCVIGZGV0YWlsEh0KCmxhdGVuY3lfbXMYBCABKA1SCWxhdGVu'
    'Y3lNcw==');

@$core.Deprecated('Use preflightReplyDescriptor instead')
const PreflightReply$json = {
  '1': 'PreflightReply',
  '2': [
    {'1': 'ok', '3': 1, '4': 1, '5': 8, '10': 'ok'},
    {
      '1': 'probes',
      '3': 2,
      '4': 3,
      '5': 11,
      '6': '.agent.v1.PreflightProbe',
      '10': 'probes'
    },
  ],
};

/// Descriptor for `PreflightReply`. Decode as a `google.protobuf.DescriptorProto`.
final $typed_data.Uint8List preflightReplyDescriptor = $convert.base64Decode(
    'Cg5QcmVmbGlnaHRSZXBseRIOCgJvaxgBIAEoCFICb2sSMAoGcHJvYmVzGAIgAygLMhguYWdlbn'
    'QudjEuUHJlZmxpZ2h0UHJvYmVSBnByb2Jlcw==');
