# A sample image.
FROM debian:stable AS build
ARG VERSION=1.0
RUN apt-get update && apt-get install -y make
COPY . /src
WORKDIR /src
CMD ["make", "all"]
