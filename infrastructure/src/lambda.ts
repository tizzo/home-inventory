import * as pulumi from "@pulumi/pulumi";
import * as aws from "@pulumi/aws";
import {
  StackConfig,
  RegionProviders,
  DatabaseOutputs,
  IAMOutputs,
  StorageOutputs,
  LambdaOutputs,
} from "./types.js";

export function createLambdaFunctions(
  config: StackConfig,
  providers: RegionProviders,
  database: DatabaseOutputs,
  storage: StorageOutputs,
  iamOutputs: IAMOutputs
): LambdaOutputs {
  // Lambda function configuration (shared between regions)
  const lambdaConfig = {
    runtime: "provided.al2023" as aws.lambda.Runtime,
    architectures: ["arm64"],
    handler: "bootstrap",
    memorySize: 512,
    timeout: 30,
    role: iamOutputs.lambdaRole.arn,
    tracingConfig: { mode: "Active" as const }, // Enable X-Ray
  };

  // Environment shared by the API and worker functions in one region
  const regionEnvironment = (
    databaseUrl: pulumi.Input<string>,
    bucket: pulumi.Input<string>,
    region: string
  ): Record<string, pulumi.Input<string>> => ({
    DATABASE_URL: databaseUrl,
    GOOGLE_CLIENT_ID: config.googleClientId,
    GOOGLE_CLIENT_SECRET: config.googleClientSecret,
    GOOGLE_REDIRECT_URL: pulumi.interpolate`https://${config.domainName}/api/auth/callback`,
    APP_BASE_URL: pulumi.interpolate`https://${config.domainName}`,
    ANTHROPIC_API_KEY: config.anthropicApiKey,
    RECAPTCHA_SECRET_KEY: config.recaptchaSecretKey,
    S3_BUCKET: bucket,
    S3_REGION: region,
    ALLOWED_EMAILS: config.allowedEmails,
    RUST_LOG: "info",
    // AWS_LAMBDA_FUNCTION_NAME is automatically set by AWS Lambda
  });

  const envEast = regionEnvironment(
    database.connectionStringEast,
    storage.photoBucket.id,
    "us-east-1"
  );
  const envWest = regionEnvironment(
    database.connectionStringWest,
    storage.photoBucketReplica.id,
    "us-east-2"
  );

  // Floor plan suggestion workers. AI placement can take longer than API
  // Gateway's 30 second limit, so the API records a job and invokes the worker
  // asynchronously. Same binary; WORKER_MODE makes it run jobs instead of HTTP.
  // Only the worker gets the longer timeout. Names must keep the
  // backend-east-N- prefix the deploy role is scoped to.
  const workerConfig = {
    ...lambdaConfig,
    timeout: 300,
    code: new pulumi.asset.FileArchive("./dist/bootstrap.zip"),
  };

  const workerEast = new aws.lambda.Function(
    "backend-east-1-worker",
    {
      ...workerConfig,
      environment: {
        variables: { ...envEast, WORKER_MODE: "floor_plan_suggestions" },
      },
    },
    { provider: providers.east }
  );

  const workerWest = new aws.lambda.Function(
    "backend-east-2-worker",
    {
      ...workerConfig,
      environment: {
        variables: { ...envWest, WORKER_MODE: "floor_plan_suggestions" },
      },
    },
    { provider: providers.west }
  );

  // A failed job is recorded on the job itself; a retry would only repeat a
  // slow, paid request the user has already been told failed.
  new aws.lambda.FunctionEventInvokeConfig(
    "backend-east-1-worker-invoke-config",
    { functionName: workerEast.name, maximumRetryAttempts: 0 },
    { provider: providers.east }
  );
  new aws.lambda.FunctionEventInvokeConfig(
    "backend-east-2-worker-invoke-config",
    { functionName: workerWest.name, maximumRetryAttempts: 0 },
    { provider: providers.west }
  );

  // Let the API functions start jobs. The role's permissions boundary (in
  // aws-foundation) must also allow this.
  new aws.iam.RolePolicy(
    "lambda-invoke-worker-policy",
    {
      role: iamOutputs.lambdaRole.id,
      policy: pulumi.all([workerEast.arn, workerWest.arn]).apply(([east, west]) =>
        JSON.stringify({
          Version: "2012-10-17",
          Statement: [
            {
              Effect: "Allow",
              Action: ["lambda:InvokeFunction"],
              Resource: [east, west],
            },
          ],
        })
      ),
    },
    { provider: providers.east }
  );

  // Lambda function in us-east-1
  const lambdaEast = new aws.lambda.Function(
    "backend-east-1",
    {
      ...lambdaConfig,
      code: new pulumi.asset.FileArchive("./dist/bootstrap.zip"),
      environment: {
        variables: { ...envEast, FLOOR_PLAN_WORKER_FUNCTION: workerEast.name },
      },
    },
    { provider: providers.east }
  );

  // Lambda function in us-east-2
  const lambdaWest = new aws.lambda.Function(
    "backend-east-2",
    {
      ...lambdaConfig,
      code: new pulumi.asset.FileArchive("./dist/bootstrap.zip"),
      environment: {
        variables: { ...envWest, FLOOR_PLAN_WORKER_FUNCTION: workerWest.name },
      },
    },
    { provider: providers.west }
  );

  // API Gateway HTTP API for us-east-1
  const apiEast = new aws.apigatewayv2.Api(
    "api-east-1",
    {
      protocolType: "HTTP",
      corsConfiguration: {
        allowOrigins: [pulumi.interpolate`https://${config.domainName}`],
        allowMethods: ["GET", "POST", "PUT", "DELETE", "OPTIONS"],
        allowHeaders: ["Content-Type", "Authorization", "Cookie"],
        allowCredentials: true,
      },
    },
    { provider: providers.east }
  );

  // Lambda integration for us-east-1
  const integrationEast = new aws.apigatewayv2.Integration(
    "lambda-integration-east-1",
    {
      apiId: apiEast.id,
      integrationType: "AWS_PROXY",
      integrationUri: lambdaEast.arn,
      payloadFormatVersion: "2.0",
    },
    { provider: providers.east }
  );

  // Default route for us-east-1
  new aws.apigatewayv2.Route(
    "default-route-east-1",
    {
      apiId: apiEast.id,
      routeKey: "$default",
      target: pulumi.interpolate`integrations/${integrationEast.id}`,
    },
    { provider: providers.east }
  );

  // Auto-deploy stage for us-east-1
  new aws.apigatewayv2.Stage(
    "prod-east-1",
    {
      apiId: apiEast.id,
      name: "$default",
      autoDeploy: true,
    },
    { provider: providers.east }
  );

  // Grant API Gateway invoke permission for us-east-1
  new aws.lambda.Permission(
    "api-invoke-east-1",
    {
      action: "lambda:InvokeFunction",
      function: lambdaEast.name,
      principal: "apigateway.amazonaws.com",
      sourceArn: pulumi.interpolate`${apiEast.executionArn}/*/*`,
    },
    { provider: providers.east }
  );

  // API Gateway HTTP API for us-east-2
  const apiWest = new aws.apigatewayv2.Api(
    "api-east-2",
    {
      protocolType: "HTTP",
      corsConfiguration: {
        allowOrigins: [pulumi.interpolate`https://${config.domainName}`],
        allowMethods: ["GET", "POST", "PUT", "DELETE", "OPTIONS"],
        allowHeaders: ["Content-Type", "Authorization", "Cookie"],
        allowCredentials: true,
      },
    },
    { provider: providers.west }
  );

  // Lambda integration for us-east-2
  const integrationWest = new aws.apigatewayv2.Integration(
    "lambda-integration-east-2",
    {
      apiId: apiWest.id,
      integrationType: "AWS_PROXY",
      integrationUri: lambdaWest.arn,
      payloadFormatVersion: "2.0",
    },
    { provider: providers.west }
  );

  // Default route for us-east-2
  new aws.apigatewayv2.Route(
    "default-route-east-2",
    {
      apiId: apiWest.id,
      routeKey: "$default",
      target: pulumi.interpolate`integrations/${integrationWest.id}`,
    },
    { provider: providers.west }
  );

  // Auto-deploy stage for us-east-2
  new aws.apigatewayv2.Stage(
    "prod-east-2",
    {
      apiId: apiWest.id,
      name: "$default",
      autoDeploy: true,
    },
    { provider: providers.west }
  );

  // Grant API Gateway invoke permission for us-east-2
  new aws.lambda.Permission(
    "api-invoke-east-2",
    {
      action: "lambda:InvokeFunction",
      function: lambdaWest.name,
      principal: "apigateway.amazonaws.com",
      sourceArn: pulumi.interpolate`${apiWest.executionArn}/*/*`,
    },
    { provider: providers.west }
  );

  return {
    lambdaEast,
    lambdaWest,
    apiEast,
    apiWest,
    apiEndpointEast: apiEast.apiEndpoint,
    apiEndpointWest: apiWest.apiEndpoint,
  };
}
